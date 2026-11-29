//! Unix domain socket `SCM_RIGHTS` file-descriptor passing and `SO_PEERCRED` peer authentication.
//!
//! All `msghdr`/`cmsghdr` pointer arithmetic and `unsafe` syscalls are encapsulated here behind
//! 100% safe Rust functions using [`BorrowedFd`] and [`OwnedFd`].
//!
//! # Security Properties
//!
//! - Uses `MSG_CMSG_CLOEXEC` on Linux (and immediate `FD_CLOEXEC` fallback on non-Linux Unix) so
//!   received file descriptors never leak across `execve`.
//! - Wraps every received raw file descriptor into [`OwnedFd`] immediately upon extraction so
//!   `MSG_CTRUNC` or protocol validation errors never leak file descriptors.
//! - Enforces caller-supplied `max_payload` and `max_fds` bounds in [`recv_all_fds`] before
//!   allocating memory or reading continuation chunks.

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;

use crate::error::RingError;

/// Maximum number of file descriptors sent in a single `sendmsg(2)` call.
///
/// Chosen safely below Linux's kernel `SCM_MAX_FD` limit (253). Larger transfers are split
/// automatically by [`send_all_fds`] and reassembled by [`recv_all_fds`].
pub const MAX_FDS_PER_MSG: usize = 128;

/// Maximum payload bytes sent in a single chunk by [`send_all_fds`] so both `SOCK_STREAM` and
/// `SOCK_SEQPACKET` sockets handle arbitrarily large payloads cleanly.
const MAX_PAYLOAD_CHUNK: usize = 32 * 1024;

/// Chunk-0 header magic for [`send_all_fds`] / [`recv_all_fds`].
const FDPASS_MAGIC_HEAD: [u8; 4] = *b"RVFD";

/// Continuation chunk header magic for [`send_all_fds`] / [`recv_all_fds`].
const FDPASS_MAGIC_CONT: [u8; 4] = *b"RVFC";

/// Wire version for framed [`send_all_fds`] / [`recv_all_fds`] headers.
const FDPASS_VERSION: u16 = 1;

/// Fixed header size (bytes) for [`send_all_fds`] / [`recv_all_fds`] control frames.
const FDPASS_HDR_LEN: usize = 16;

/// Kernel-authenticated credentials of the peer connected to a Unix domain socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PeerCred {
    /// Peer process ID (`-1` on platforms that cannot report peer PID).
    pub pid: i32,
    /// Peer effective user ID.
    pub uid: u32,
    /// Peer effective group ID.
    pub gid: u32,
}

/// Sends `payload` together with up to [`MAX_FDS_PER_MSG`] file descriptors over a connected Unix
/// domain socket using `sendmsg(2)` and `SCM_RIGHTS`.
///
/// Returns the number of payload bytes accepted by the kernel.
///
/// Requires `payload` to be non-empty whenever `fds` is non-empty (Unix `SOCK_STREAM` sockets
/// require at least one byte of normal data to carry ancillary control data).
pub fn send_fds(
    sock: impl AsFd,
    payload: &[u8],
    fds: &[BorrowedFd<'_>],
) -> Result<usize, RingError> {
    let sock = sock.as_fd();
    if fds.len() > MAX_FDS_PER_MSG {
        return Err(RingError::InvalidConfig(
            "fd count exceeds MAX_FDS_PER_MSG; use send_all_fds for larger batches",
        ));
    }
    if payload.is_empty() && !fds.is_empty() {
        return Err(RingError::InvalidConfig(
            "send_fds requires a non-empty payload when passing file descriptors",
        ));
    }

    let mut iov = libc::iovec {
        iov_base: if payload.is_empty() {
            ptr::null_mut()
        } else {
            payload.as_ptr().cast_mut().cast::<libc::c_void>()
        },
        iov_len: payload.len(),
    };

    // 8-byte aligned zeroed control buffer matching `cmsghdr` alignment on 32- and 64-bit Unix.
    let mut cmsg_buf: Vec<u64> = Vec::new();
    let fds_bytes = fds
        .len()
        .checked_mul(core::mem::size_of::<RawFd>())
        .ok_or(RingError::InvalidConfig("fd list size overflow"))?;

    // SAFETY: `libc::msghdr` is a plain C struct safe to zero-initialize (avoiding uninitialized
    // private padding fields present on musl/BSD).
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;

    if !fds.is_empty() {
        let fds_bytes_u32 = u32::try_from(fds_bytes)
            .map_err(|_| RingError::InvalidConfig("fd list byte size exceeds u32"))?;
        // SAFETY: `CMSG_SPACE` is a pure size calculation for `fds_bytes_u32` ancillary bytes.
        let space = unsafe { libc::CMSG_SPACE(fds_bytes_u32) } as usize;
        cmsg_buf.resize(space.div_ceil(core::mem::size_of::<u64>()), 0u64);

        msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = space as _;

        // SAFETY: `msg.msg_control` points to `space` zeroed bytes aligned to 8 bytes, which is
        // sufficient for one `cmsghdr` followed by `fds_bytes` bytes of payload.
        let cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        if cmsg.is_null() {
            return Err(RingError::Protocol("CMSG_FIRSTHDR returned null"));
        }

        // SAFETY: `cmsg` is non-null, properly aligned, and strictly inside `cmsg_buf`.
        unsafe {
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fds_bytes_u32) as _;

            let data_ptr = libc::CMSG_DATA(cmsg);
            for (idx, fd) in fds.iter().enumerate() {
                let raw: RawFd = fd.as_raw_fd();
                ptr::write_unaligned(
                    data_ptr
                        .add(idx * core::mem::size_of::<RawFd>())
                        .cast::<RawFd>(),
                    raw,
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    let flags: libc::c_int = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags: libc::c_int = 0;

    loop {
        // SAFETY: `sock` is a valid borrowed fd, `msg` references valid `iov` and `cmsg_buf`
        // slices that outlive this call, and `flags` are valid `sendmsg` flags.
        let rc = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, flags) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset => {
                return Err(RingError::Closed);
            }
            _ => return Err(RingError::Io(err)),
        }
    }
}

/// Receives payload bytes and up to `max_fds` file descriptors from a connected Unix domain socket
/// using `recvmsg(2)` and `SCM_RIGHTS`.
///
/// On Linux, passes `MSG_CMSG_CLOEXEC` so every received file descriptor is atomically marked
/// close-on-exec. On non-Linux Unix targets, sets `FD_CLOEXEC` immediately after receipt.
///
/// Returns `(bytes_read, received_fds)`. Returns [`RingError::Closed`] on peer EOF.
pub fn recv_fds(
    sock: impl AsFd,
    payload_buf: &mut [u8],
    max_fds: usize,
) -> Result<(usize, Vec<OwnedFd>), RingError> {
    let sock = sock.as_fd();
    if payload_buf.is_empty() {
        return Err(RingError::InvalidConfig(
            "recv_fds requires a non-empty payload buffer",
        ));
    }

    let mut iov = libc::iovec {
        iov_base: payload_buf.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: payload_buf.len(),
    };

    let mut cmsg_buf: Vec<u64> = Vec::new();
    let mut cmsg_space = 0usize;

    // SAFETY: `libc::msghdr` is safe to zero-initialize before populating fields.
    let mut msg: libc::msghdr = unsafe { core::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1 as _;

    if max_fds > 0 {
        let fds_bytes = max_fds
            .checked_mul(core::mem::size_of::<RawFd>())
            .and_then(|b| u32::try_from(b).ok())
            .ok_or(RingError::InvalidConfig("max_fds buffer size overflow"))?;
        // SAFETY: `CMSG_SPACE` and `CMSG_LEN` are pure size calculations.
        let hdr_space = unsafe { libc::CMSG_SPACE(0) } as usize;
        // Guard against `u32` wraparound inside `CMSG_SPACE(fds_bytes)` when `fds_bytes` is near
        // `u32::MAX`.
        let max_safe_bytes = (u32::MAX as usize).saturating_sub(hdr_space + 16);
        if (fds_bytes as usize) > max_safe_bytes {
            return Err(RingError::InvalidConfig("max_fds CMSG_SPACE overflow"));
        }
        // SAFETY: `fds_bytes <= max_safe_bytes`, so `CMSG_SPACE` cannot wrap `c_uint`.
        cmsg_space = unsafe { libc::CMSG_SPACE(fds_bytes) } as usize;
        if cmsg_space < (fds_bytes as usize) + hdr_space {
            return Err(RingError::InvalidConfig("max_fds CMSG_SPACE overflow"));
        }
        cmsg_buf.resize(cmsg_space.div_ceil(core::mem::size_of::<u64>()), 0u64);

        msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
        msg.msg_controllen = cmsg_space as _;
    }

    #[cfg(target_os = "linux")]
    let flags: libc::c_int = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags: libc::c_int = 0;

    let n = loop {
        // SAFETY: `sock` is a valid borrowed fd, `msg` points to valid writable `payload_buf` and
        // `cmsg_buf` buffers that outlive the syscall, and `flags` are valid `recvmsg` flags.
        let rc = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, flags) };
        if rc >= 0 {
            break rc as usize;
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => {
                return Err(RingError::Closed);
            }
            _ => return Err(RingError::Io(err)),
        }
    };

    // Extract and take ownership of ALL received fds BEFORE checking error flags (MSG_CTRUNC /
    // EOF / MSG_TRUNC) so that any error path cleanly closes every kernel-installed fd via RAII.
    let mut received_fds: Vec<OwnedFd> = Vec::new();
    let mut parse_err: Option<RingError> = None;

    if max_fds > 0 && (msg.msg_controllen as usize) > 0 {
        let buf_start = cmsg_buf.as_ptr().cast::<u8>() as usize;
        let actual_controllen = (msg.msg_controllen as usize).min(cmsg_space);
        let buf_end = buf_start + actual_controllen;
        // SAFETY: `CMSG_LEN(0)` computes the constant offset from `cmsghdr` to `CMSG_DATA`.
        let header_len = unsafe { libc::CMSG_LEN(0) } as usize;

        // SAFETY: `msg` was populated by a successful `recvmsg` using `cmsg_buf`.
        let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        while !cmsg.is_null() {
            // SAFETY: `cmsg` was returned by `CMSG_FIRSTHDR`/`CMSG_NXTHDR` within `cmsg_buf`.
            let (level, ty, cmsg_len) = unsafe {
                (
                    (*cmsg).cmsg_level,
                    (*cmsg).cmsg_type,
                    (*cmsg).cmsg_len as usize,
                )
            };

            if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS {
                if cmsg_len < header_len {
                    parse_err = Some(RingError::Protocol("malformed SCM_RIGHTS cmsg_len"));
                } else {
                    let data_len = cmsg_len - header_len;
                    let fd_count = data_len / core::mem::size_of::<RawFd>();
                    // SAFETY: `cmsg` is valid and within `cmsg_buf`.
                    let data_ptr = unsafe { libc::CMSG_DATA(cmsg) };
                    let data_start = data_ptr as usize;
                    let data_end =
                        data_start.saturating_add(fd_count * core::mem::size_of::<RawFd>());

                    if data_start < buf_start || data_end > buf_end {
                        parse_err =
                            Some(RingError::Protocol("SCM_RIGHTS cmsg extends past buffer"));
                    } else {
                        for idx in 0..fd_count {
                            // SAFETY: `idx * size_of::<RawFd>()` is within `[data_start, data_end]`
                            // inside `cmsg_buf`; unaligned read handles 4-byte aligned `CMSG_DATA`.
                            let raw_fd = unsafe {
                                ptr::read_unaligned(
                                    data_ptr
                                        .add(idx * core::mem::size_of::<RawFd>())
                                        .cast::<RawFd>(),
                                )
                            };
                            if raw_fd >= 0 {
                                // SAFETY: The kernel just installed `raw_fd` into our fd table via
                                // `SCM_RIGHTS`; taking ownership here guarantees closing on drop.
                                let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                                #[cfg(not(target_os = "linux"))]
                                {
                                    let _ = set_fd_cloexec(owned.as_fd());
                                }
                                received_fds.push(owned);
                            }
                        }
                    }
                }
            }

            // SAFETY: `msg` and `cmsg` are valid pointers from the current `recvmsg` buffer.
            cmsg = unsafe { libc::CMSG_NXTHDR(&msg, cmsg) };
        }
    }

    if let Some(err) = parse_err {
        return Err(err);
    }
    if (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(RingError::Protocol(
            "ancillary control data truncated (MSG_CTRUNC)",
        ));
    }
    if (msg.msg_flags & libc::MSG_TRUNC) != 0 {
        return Err(RingError::Protocol("socket payload truncated (MSG_TRUNC)"));
    }
    if n == 0 {
        return Err(RingError::Closed);
    }
    if received_fds.len() > max_fds {
        return Err(RingError::Protocol(
            "peer delivered more file descriptors than max_fds",
        ));
    }

    Ok((n, received_fds))
}

/// Sends an arbitrary `payload` (including empty payloads) and an arbitrary number of file
/// descriptors (including batches larger than Linux's `SCM_MAX_FD = 253`), transparently chunking
/// descriptors in groups of at most [`MAX_FDS_PER_MSG`].
///
/// Pair with [`recv_all_fds`]. Works cleanly on both `SOCK_STREAM` and `SOCK_SEQPACKET` Unix
/// domain sockets.
pub fn send_all_fds(
    sock: impl AsFd,
    payload: &[u8],
    fds: &[BorrowedFd<'_>],
) -> Result<(), RingError> {
    let sock = sock.as_fd();
    let total_fds = u32::try_from(fds.len())
        .map_err(|_| RingError::InvalidConfig("total fd count exceeds u32::MAX"))?;
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| RingError::InvalidConfig("payload length exceeds u32::MAX"))?;

    // Chunk 0 carries the fixed 16-byte header + up to MAX_FDS_PER_MSG descriptors.
    let first_count = fds.len().min(MAX_FDS_PER_MSG);
    let mut hdr0 = [0u8; FDPASS_HDR_LEN];
    hdr0[0..4].copy_from_slice(&FDPASS_MAGIC_HEAD);
    hdr0[4..6].copy_from_slice(&FDPASS_VERSION.to_le_bytes());
    hdr0[6..8].copy_from_slice(&(first_count as u16).to_le_bytes());
    hdr0[8..12].copy_from_slice(&total_fds.to_le_bytes());
    hdr0[12..16].copy_from_slice(&payload_len.to_le_bytes());

    send_exact_with_fds(sock, &hdr0, &fds[..first_count])?;

    // Send any remaining descriptors in continuation chunks of at most MAX_FDS_PER_MSG.
    let mut offset = first_count;
    while offset < fds.len() {
        let count = (fds.len() - offset).min(MAX_FDS_PER_MSG);
        let mut hdr_cont = [0u8; FDPASS_HDR_LEN];
        hdr_cont[0..4].copy_from_slice(&FDPASS_MAGIC_CONT);
        hdr_cont[4..6].copy_from_slice(&FDPASS_VERSION.to_le_bytes());
        hdr_cont[6..8].copy_from_slice(&(count as u16).to_le_bytes());
        hdr_cont[8..12].copy_from_slice(&(offset as u32).to_le_bytes());
        hdr_cont[12..16].copy_from_slice(&0u32.to_le_bytes());

        send_exact_with_fds(sock, &hdr_cont, &fds[offset..offset + count])?;
        offset += count;
    }

    // Send payload bytes in bounded chunks (supporting both SOCK_STREAM and SOCK_SEQPACKET).
    let mut sent = 0usize;
    while sent < payload.len() {
        let chunk_end = (sent + MAX_PAYLOAD_CHUNK).min(payload.len());
        let n = send_fds(sock, &payload[sent..chunk_end], &[])?;
        if n == 0 {
            return Err(RingError::Closed);
        }
        sent += n;
    }

    Ok(())
}

/// Receives a framed message and all its associated file descriptors sent by [`send_all_fds`].
///
/// Enforces `max_payload` and `max_fds` bounds immediately after validating the initial 16-byte
/// header, preventing memory or file-descriptor exhaustion by untrusted peers.
pub fn recv_all_fds(
    sock: impl AsFd,
    max_payload: usize,
    max_fds: usize,
) -> Result<(Vec<u8>, Vec<OwnedFd>), RingError> {
    let sock = sock.as_fd();
    let mut hdr0 = [0u8; FDPASS_HDR_LEN];
    let first_cap = max_fds.min(MAX_FDS_PER_MSG);
    let mut all_fds = recv_exact_with_fds(sock, &mut hdr0, first_cap)?;

    if hdr0[0..4] != FDPASS_MAGIC_HEAD {
        return Err(RingError::Protocol("invalid fdpass header magic"));
    }
    let version = u16::from_le_bytes([hdr0[4], hdr0[5]]);
    if version != FDPASS_VERSION {
        return Err(RingError::UnsupportedVersion {
            found: version,
            min: FDPASS_VERSION,
            max: FDPASS_VERSION,
        });
    }
    let chunk_fds = u16::from_le_bytes([hdr0[6], hdr0[7]]) as usize;
    let total_fds = u32::from_le_bytes([hdr0[8], hdr0[9], hdr0[10], hdr0[11]]) as usize;
    let payload_len = u32::from_le_bytes([hdr0[12], hdr0[13], hdr0[14], hdr0[15]]) as usize;

    if total_fds > max_fds {
        return Err(RingError::Protocol(
            "peer advertised more file descriptors than max_fds",
        ));
    }
    if payload_len > max_payload {
        return Err(RingError::Protocol(
            "peer advertised payload larger than max_payload",
        ));
    }
    if chunk_fds > MAX_FDS_PER_MSG || chunk_fds > total_fds || all_fds.len() != chunk_fds {
        return Err(RingError::Protocol(
            "fd count in initial chunk does not match header",
        ));
    }

    all_fds.reserve(total_fds.saturating_sub(all_fds.len()));

    while all_fds.len() < total_fds {
        let remaining = total_fds - all_fds.len();
        let expected_cap = remaining.min(MAX_FDS_PER_MSG);
        let mut hdr_cont = [0u8; FDPASS_HDR_LEN];
        let chunk = recv_exact_with_fds(sock, &mut hdr_cont, expected_cap)?;

        if hdr_cont[0..4] != FDPASS_MAGIC_CONT {
            return Err(RingError::Protocol("invalid fdpass continuation magic"));
        }
        let cont_ver = u16::from_le_bytes([hdr_cont[4], hdr_cont[5]]);
        if cont_ver != FDPASS_VERSION {
            return Err(RingError::UnsupportedVersion {
                found: cont_ver,
                min: FDPASS_VERSION,
                max: FDPASS_VERSION,
            });
        }
        let cont_fds = u16::from_le_bytes([hdr_cont[6], hdr_cont[7]]) as usize;
        let fd_offset =
            u32::from_le_bytes([hdr_cont[8], hdr_cont[9], hdr_cont[10], hdr_cont[11]]) as usize;
        let reserved = u32::from_le_bytes([hdr_cont[12], hdr_cont[13], hdr_cont[14], hdr_cont[15]]);

        if reserved != 0
            || fd_offset != all_fds.len()
            || cont_fds == 0
            || cont_fds > MAX_FDS_PER_MSG
            || chunk.len() != cont_fds
            || all_fds.len() + cont_fds > total_fds
        {
            return Err(RingError::Protocol(
                "invalid fdpass continuation chunk metadata",
            ));
        }

        all_fds.extend(chunk);
    }

    let mut payload = vec![0u8; payload_len];
    let mut got = 0usize;
    while got < payload_len {
        let (n, extra_fds) = recv_fds(sock, &mut payload[got..], 0)?;
        if !extra_fds.is_empty() {
            return Err(RingError::Protocol(
                "unexpected file descriptors attached to payload chunk",
            ));
        }
        got += n;
    }

    Ok((payload, all_fds))
}

/// Queries kernel-authenticated credentials of the connected peer on a Unix domain socket.
///
/// Uses `SO_PEERCRED` on Linux, and `getpeereid` + `LOCAL_PEERPID` on macOS.
pub fn peer_cred(sock: impl AsFd) -> Result<PeerCred, RingError> {
    let sock = sock.as_fd();
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `libc::ucred` is a plain C struct safe to zero-initialize.
        let mut cred: libc::ucred = unsafe { core::mem::zeroed() };
        let mut len = core::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `sock` is a valid borrowed fd, `cred` is writable with size `len`.
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
                &mut len,
            )
        };
        if rc < 0 {
            return Err(RingError::Io(io::Error::last_os_error()));
        }
        if len as usize != core::mem::size_of::<libc::ucred>() {
            return Err(RingError::Protocol("unexpected SO_PEERCRED struct size"));
        }
        Ok(PeerCred {
            pid: cred.pid,
            uid: cred.uid,
            gid: cred.gid,
        })
    }

    #[cfg(target_os = "macos")]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `sock` is valid and `uid`/`gid` are valid writable out-pointers.
        let rc = unsafe { libc::getpeereid(sock.as_raw_fd(), &mut uid, &mut gid) };
        if rc < 0 {
            return Err(RingError::Io(io::Error::last_os_error()));
        }
        let mut pid: libc::pid_t = -1;
        let mut len = core::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `sock` is valid and `pid` is a valid writable `pid_t` with size `len`.
        let pid_rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast::<libc::c_void>(),
                &mut len,
            )
        };
        if pid_rc < 0 {
            return Err(RingError::Io(io::Error::last_os_error()));
        }
        Ok(PeerCred { pid, uid, gid })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `sock` is valid and `uid`/`gid` are valid writable out-pointers.
        let rc = unsafe { libc::getpeereid(sock.as_raw_fd(), &mut uid, &mut gid) };
        if rc < 0 {
            return Err(RingError::Io(io::Error::last_os_error()));
        }
        Ok(PeerCred { pid: -1, uid, gid })
    }
}

/// Creates a connected pair of close-on-exec Unix domain sockets suitable for `SCM_RIGHTS`.
///
/// Uses `SOCK_STREAM` for uniform portability across Linux and macOS (all higher-level helpers use
/// explicit framing), and disables `SIGPIPE` on macOS/BSD via `SO_NOSIGPIPE`.
pub(crate) fn create_unix_socketpair() -> Result<(OwnedFd, OwnedFd), RingError> {
    let mut sv = [0 as libc::c_int; 2];

    #[cfg(target_os = "linux")]
    let sock_type = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let sock_type = libc::SOCK_STREAM;

    // SAFETY: `sv` is a valid writable 2-element array for `socketpair(2)`.
    let rc = unsafe { libc::socketpair(libc::AF_UNIX, sock_type, 0, sv.as_mut_ptr()) };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `socketpair` succeeded and initialized `sv[0]` and `sv[1]` as fresh owned fds.
    let a = unsafe { OwnedFd::from_raw_fd(sv[0]) };
    // SAFETY: `socketpair` succeeded and initialized `sv[1]` as a fresh owned fd.
    let b = unsafe { OwnedFd::from_raw_fd(sv[1]) };

    #[cfg(not(target_os = "linux"))]
    {
        set_fd_cloexec(a.as_fd())?;
        set_fd_cloexec(b.as_fd())?;
        set_nosigpipe(a.as_fd())?;
        set_nosigpipe(b.as_fd())?;
    }

    Ok((a, b))
}

/// Ensures `SO_NOSIGPIPE` is set on a socket where supported (no-op on Linux, which uses
/// `MSG_NOSIGNAL` per send).
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
pub(crate) fn set_nosigpipe(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    let val: libc::c_int = 1;
    // SAFETY: `fd` is valid and `val` is a valid `c_int` for `SO_NOSIGPIPE`.
    let rc = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&val as *const libc::c_int).cast::<libc::c_void>(),
            core::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
pub(crate) fn set_nosigpipe(_fd: BorrowedFd<'_>) -> Result<(), RingError> {
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_fd_cloexec(fd: BorrowedFd<'_>) -> Result<(), RingError> {
    // SAFETY: `fd` is valid; `F_GETFD` takes no extra argument.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `fd` is valid; `F_SETFD` takes a `c_int` bitmask.
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(RingError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

fn send_exact_with_fds(
    sock: BorrowedFd<'_>,
    buf: &[u8],
    fds: &[BorrowedFd<'_>],
) -> Result<(), RingError> {
    let first = send_fds(sock, buf, fds)?;
    if first == 0 {
        return Err(RingError::Closed);
    }
    let mut sent = first;
    while sent < buf.len() {
        let n = send_fds(sock, &buf[sent..], &[])?;
        if n == 0 {
            return Err(RingError::Closed);
        }
        sent += n;
    }
    Ok(())
}

fn recv_exact_with_fds(
    sock: BorrowedFd<'_>,
    buf: &mut [u8],
    max_fds: usize,
) -> Result<Vec<OwnedFd>, RingError> {
    let mut got = 0usize;
    let mut collected: Vec<OwnedFd> = Vec::new();
    while got < buf.len() {
        let remaining_cap = max_fds.saturating_sub(collected.len());
        let (n, fds) = recv_fds(sock, &mut buf[got..], remaining_cap)?;
        collected.extend(fds);
        got += n;
    }
    Ok(collected)
}
