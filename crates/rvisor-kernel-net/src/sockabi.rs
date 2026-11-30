//! Linux socket binary wire codecs (little-endian 64-bit arm64 & x86-64),
//! socket type/flag extractors, ancillary control message (`cmsghdr`) codecs,
//! errno conversion helpers, and standard socket `ioctl` constants.
//!
//! Pure safe Rust (`#![forbid(unsafe_code)]`) so `rvisor-kernel-sys` socket
//! syscall handlers can decode/encode guest memory buffers with zero `unsafe`.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::abi::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, AF_UNSPEC, Errno, PeerCredentials, SCM_CREDENTIALS,
    SCM_MAX_FD, SCM_RIGHTS, SOL_SOCKET, net_errno,
};
use crate::unix::types::{UNIX_PATH_MAX, UnixAddr};

// ============================================================================
// Lossless Errno Conversion
// ============================================================================

/// Losslessly convert a `rvisor-kernel-net` [`Errno`] to `rvisor_kernel_abi::errno::Errno`.
#[inline]
pub const fn net_errno_to_abi(e: Errno) -> rvisor_kernel_abi::errno::Errno {
    rvisor_kernel_abi::errno::Errno(e.0)
}

/// Losslessly convert a `rvisor_kernel_abi::errno::Errno` to a `rvisor-kernel-net` [`Errno`].
#[inline]
pub const fn abi_errno_to_net(e: rvisor_kernel_abi::errno::Errno) -> Errno {
    Errno(e.0)
}

// ============================================================================
// Socket Creation & `accept4` Flags (`include/linux/net.h`)
// ============================================================================

/// Non-blocking socket creation / `accept4` flag (`O_NONBLOCK` = `0o4000` = `0x800`).
pub const SOCK_NONBLOCK: i32 = 0x800;
/// Close-on-exec socket creation / `accept4` flag (`O_CLOEXEC` = `0o2000000` = `0x80000`).
pub const SOCK_CLOEXEC: i32 = 0x80000;
/// Mask extracting the base socket type (`SOCK_STREAM`, `SOCK_DGRAM`, etc.).
pub const SOCK_TYPE_MASK: i32 = 0x0f;

/// Decoded `type` argument of `socket(2)` / `socketpair(2)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DecodedSockType {
    pub sock_type: i32,
    pub nonblock: bool,
    pub cloexec: bool,
}

/// Split `sock_type_and_flags` into its base socket type and `SOCK_NONBLOCK` / `SOCK_CLOEXEC` bits.
///
/// Rejects any unknown flag bits outside `SOCK_NONBLOCK | SOCK_CLOEXEC` with `EINVAL`.
#[inline]
pub const fn decode_sock_type(sock_type_and_flags: i32) -> Result<DecodedSockType, Errno> {
    let allowed = SOCK_NONBLOCK | SOCK_CLOEXEC;
    let flags = sock_type_and_flags & !SOCK_TYPE_MASK;
    if (flags & !allowed) != 0 {
        return Err(Errno::EINVAL);
    }
    Ok(DecodedSockType {
        sock_type: sock_type_and_flags & SOCK_TYPE_MASK,
        nonblock: (flags & SOCK_NONBLOCK) != 0,
        cloexec: (flags & SOCK_CLOEXEC) != 0,
    })
}

/// Validate and decode `accept4(2)` flags into `(nonblock, cloexec)`.
///
/// Rejects any unknown flag bits outside `SOCK_NONBLOCK | SOCK_CLOEXEC` with `EINVAL`.
#[inline]
pub const fn decode_accept4_flags(flags: i32) -> Result<(bool, bool), Errno> {
    let allowed = SOCK_NONBLOCK | SOCK_CLOEXEC;
    if (flags & !allowed) != 0 {
        return Err(Errno::EINVAL);
    }
    Ok(((flags & SOCK_NONBLOCK) != 0, (flags & SOCK_CLOEXEC) != 0))
}

// ============================================================================
// Standard Socket `ioctl` Constants (`asm-generic/ioctls.h` & `linux/sockios.h`)
// ============================================================================

/// Query unread bytes available on a socket (`FIONREAD` / `SIOCINQ`).
pub const FIONREAD: u64 = 0x541B;
/// Alias for [`FIONREAD`].
pub const SIOCINQ: u64 = FIONREAD;
/// Query unsent bytes queued in the socket send buffer (`TIOCOUTQ` / `SIOCOUTQ`).
pub const TIOCOUTQ: u64 = 0x5411;
/// Alias for [`TIOCOUTQ`].
pub const SIOCOUTQ: u64 = TIOCOUTQ;
/// Set or clear non-blocking I/O mode (`O_NONBLOCK`) on a socket.
pub const FIONBIO: u64 = 0x5421;
/// Get interface flags (`IFF_*`).
pub const SIOCGIFFLAGS: u64 = 0x8913;
/// Get interface IPv4 address.
pub const SIOCGIFADDR: u64 = 0x8915;
/// Get interface IPv4 netmask.
pub const SIOCGIFNETMASK: u64 = 0x891B;
/// Get interface MTU.
pub const SIOCGIFMTU: u64 = 0x8921;
/// Get interface hardware (MAC) address.
pub const SIOCGIFHWADDR: u64 = 0x8927;
/// Get interface numeric index (`ifindex`).
pub const SIOCGIFINDEX: u64 = 0x8933;

/// Fixed `IFNAMSIZ` buffer size inside Linux `struct ifreq`.
pub const IFNAMSIZ: usize = 16;
/// Wire size of Linux 64-bit `struct ifreq` (`16 B` `ifr_name` + `24 B` union).
pub const IFREQ_LEN: usize = 40;

// ============================================================================
// Linux `sockaddr` Binary Wire Codec
// ============================================================================

/// Wire size of `struct sockaddr_in`.
pub const SOCKADDR_IN_LEN: usize = 16;
/// Wire size of `struct sockaddr_in6`.
pub const SOCKADDR_IN6_LEN: usize = 28;
/// Wire size of `struct sockaddr_nl`.
pub const SOCKADDR_NL_LEN: usize = 12;
/// Minimum wire size of `struct sockaddr_un` (`sa_family_t` only = unnamed).
pub const SOCKADDR_UN_MIN_LEN: usize = 2;
/// Maximum wire size of `struct sockaddr_un` (`2 + 108`).
pub const SOCKADDR_UN_MAX_LEN: usize = 2 + UNIX_PATH_MAX;

/// Decoded Linux socket address across `AF_UNSPEC`, `AF_INET`, `AF_INET6`, `AF_UNIX`, and `AF_NETLINK`.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum LinuxSockAddr {
    /// `AF_UNSPEC` (2 B) — used to dissolve UDP / `AF_UNIX` `SOCK_DGRAM` peer associations.
    Unspec,
    /// `AF_INET` (`struct sockaddr_in`, 16 B): `(addr, host_order_port)`.
    Inet(Ipv4Addr, u16),
    /// `AF_INET6` (`struct sockaddr_in6`, 28 B): `(addr, host_order_port, flowinfo, scope_id)`.
    Inet6(Ipv6Addr, u16, u32, u32),
    /// `AF_UNIX` (`struct sockaddr_un`, 2..=110 B): unnamed, pathname, or abstract `\0name`.
    Unix(UnixAddr),
    /// `AF_NETLINK` (`struct sockaddr_nl`, 12 B).
    Netlink { pid: u32, groups: u32 },
}

impl LinuxSockAddr {
    /// Linux `AF_*` address family tag for this address.
    #[inline]
    pub const fn family(&self) -> u16 {
        match self {
            Self::Unspec => AF_UNSPEC,
            Self::Inet(_, _) => AF_INET,
            Self::Inet6(_, _, _, _) => AF_INET6,
            Self::Unix(_) => AF_UNIX,
            Self::Netlink { .. } => AF_NETLINK,
        }
    }
}

/// Decode a little-endian Linux `struct sockaddr_*` guest buffer into a [`LinuxSockAddr`].
pub fn decode_sockaddr(bytes: &[u8]) -> Result<LinuxSockAddr, Errno> {
    if bytes.len() < 2 {
        return Err(Errno::EINVAL);
    }
    let family = u16::from_le_bytes([bytes[0], bytes[1]]);
    match family {
        AF_UNSPEC => Ok(LinuxSockAddr::Unspec),
        AF_INET => {
            if bytes.len() < SOCKADDR_IN_LEN {
                return Err(Errno::EINVAL);
            }
            let port = u16::from_be_bytes([bytes[2], bytes[3]]);
            let addr = Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]);
            Ok(LinuxSockAddr::Inet(addr, port))
        }
        AF_INET6 => {
            if bytes.len() < SOCKADDR_IN6_LEN {
                return Err(Errno::EINVAL);
            }
            let port = u16::from_be_bytes([bytes[2], bytes[3]]);
            let flowinfo = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&bytes[8..24]);
            let scope_id = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
            Ok(LinuxSockAddr::Inet6(
                Ipv6Addr::from(octets),
                port,
                flowinfo,
                scope_id,
            ))
        }
        AF_UNIX => {
            if bytes.len() > SOCKADDR_UN_MAX_LEN {
                return Err(Errno::EINVAL);
            }
            if bytes.len() == SOCKADDR_UN_MIN_LEN {
                return Ok(LinuxSockAddr::Unix(UnixAddr::Unbound));
            }
            let sun_path = &bytes[2..];
            if sun_path[0] == 0 {
                // Abstract namespace: leading NUL followed by length-delimited name bytes.
                let name = &sun_path[1..];
                if name.is_empty() {
                    return Err(Errno::EINVAL);
                }
                Ok(LinuxSockAddr::Unix(UnixAddr::Abstract(name.to_vec())))
            } else {
                // Filesystem pathname: NUL-terminated (or bounded by addrlen).
                let end = sun_path
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(sun_path.len());
                let path = &sun_path[..end];
                if path.is_empty() || path.len() >= UNIX_PATH_MAX {
                    return Err(Errno::EINVAL);
                }
                Ok(LinuxSockAddr::Unix(UnixAddr::Pathname(path.to_vec())))
            }
        }
        AF_NETLINK => {
            if bytes.len() < SOCKADDR_NL_LEN {
                return Err(Errno::EINVAL);
            }
            let pid = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            let groups = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
            Ok(LinuxSockAddr::Netlink { pid, groups })
        }
        _ => Err(net_errno::EAFNOSUPPORT),
    }
}

/// Encode `addr` into its Linux binary `struct sockaddr_*` wire representation, truncated
/// to at most `max_len` bytes, while returning `(truncated_bytes, full_untruncated_socklen)`
/// per POSIX/Linux `getsockname`/`getpeername`/`accept`/`recvfrom` semantics.
pub fn encode_sockaddr(addr: &LinuxSockAddr, max_len: usize) -> (Vec<u8>, u32) {
    let mut full = match addr {
        LinuxSockAddr::Unspec => AF_UNSPEC.to_le_bytes().to_vec(),
        LinuxSockAddr::Inet(ip, port) => {
            let mut buf = [0u8; SOCKADDR_IN_LEN];
            buf[0..2].copy_from_slice(&AF_INET.to_le_bytes());
            buf[2..4].copy_from_slice(&port.to_be_bytes());
            buf[4..8].copy_from_slice(&ip.octets());
            buf.to_vec()
        }
        LinuxSockAddr::Inet6(ip, port, flowinfo, scope_id) => {
            let mut buf = [0u8; SOCKADDR_IN6_LEN];
            buf[0..2].copy_from_slice(&AF_INET6.to_le_bytes());
            buf[2..4].copy_from_slice(&port.to_be_bytes());
            buf[4..8].copy_from_slice(&flowinfo.to_be_bytes());
            buf[8..24].copy_from_slice(&ip.octets());
            buf[24..28].copy_from_slice(&scope_id.to_le_bytes());
            buf.to_vec()
        }
        LinuxSockAddr::Unix(uaddr) => match uaddr {
            UnixAddr::Unbound => AF_UNIX.to_le_bytes().to_vec(),
            UnixAddr::Pathname(path) => {
                let capped = path.len().min(UNIX_PATH_MAX - 1);
                let mut buf = Vec::with_capacity(2 + capped + 1);
                buf.extend_from_slice(&AF_UNIX.to_le_bytes());
                buf.extend_from_slice(&path[..capped]);
                buf.push(0);
                buf
            }
            UnixAddr::Abstract(name) => {
                let capped = name.len().min(UNIX_PATH_MAX - 1);
                let mut buf = Vec::with_capacity(3 + capped);
                buf.extend_from_slice(&AF_UNIX.to_le_bytes());
                buf.push(0);
                buf.extend_from_slice(&name[..capped]);
                buf
            }
        },
        LinuxSockAddr::Netlink { pid, groups } => {
            let mut buf = [0u8; SOCKADDR_NL_LEN];
            buf[0..2].copy_from_slice(&AF_NETLINK.to_le_bytes());
            buf[2..4].copy_from_slice(&0u16.to_le_bytes());
            buf[4..8].copy_from_slice(&pid.to_le_bytes());
            buf[8..12].copy_from_slice(&groups.to_le_bytes());
            buf.to_vec()
        }
    };
    let full_len = full.len() as u32;
    full.truncate(max_len);
    (full, full_len)
}

// ============================================================================
// Linux 64-bit `struct iovec` (16 B) & `struct msghdr` (56 B)
// ============================================================================

/// Linux 64-bit `struct iovec` (16 bytes LE on arm64 & x86-64).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxIovec {
    pub iov_base: u64,
    pub iov_len: u64,
}

impl LinuxIovec {
    pub const WIRE_LEN: usize = 16;

    pub fn decode(bytes: &[u8]) -> Result<Self, Errno> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            iov_base: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            iov_len: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        })
    }

    pub fn encode(self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.iov_base.to_le_bytes());
        out[8..16].copy_from_slice(&self.iov_len.to_le_bytes());
        out
    }
}

/// Linux 64-bit `struct msghdr` (56 bytes LE on arm64 & x86-64).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxMsgHdr {
    pub msg_name: u64,
    pub msg_namelen: u32,
    pub msg_iov: u64,
    pub msg_iovlen: u64,
    pub msg_control: u64,
    pub msg_controllen: u64,
    pub msg_flags: u32,
}

impl LinuxMsgHdr {
    pub const WIRE_LEN: usize = 56;

    pub fn decode(bytes: &[u8]) -> Result<Self, Errno> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            msg_name: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            msg_namelen: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            // bytes[12..16]: implicit 4-byte alignment padding
            msg_iov: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            msg_iovlen: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            msg_control: u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
            msg_controllen: u64::from_le_bytes(bytes[40..48].try_into().unwrap()),
            msg_flags: u32::from_le_bytes(bytes[48..52].try_into().unwrap()),
            // bytes[52..56]: trailing 4-byte struct padding
        })
    }

    pub fn encode(self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.msg_name.to_le_bytes());
        out[8..12].copy_from_slice(&self.msg_namelen.to_le_bytes());
        out[16..24].copy_from_slice(&self.msg_iov.to_le_bytes());
        out[24..32].copy_from_slice(&self.msg_iovlen.to_le_bytes());
        out[32..40].copy_from_slice(&self.msg_control.to_le_bytes());
        out[40..48].copy_from_slice(&self.msg_controllen.to_le_bytes());
        out[48..52].copy_from_slice(&self.msg_flags.to_le_bytes());
        out
    }
}

// ============================================================================
// Linux 64-bit `struct cmsghdr` (16 B header, 8-byte `CMSG_ALIGN`)
// ============================================================================

/// Wire size of 64-bit Linux `struct cmsghdr`.
pub const CMSG_HDR_LEN: usize = 16;
/// Alignment granularity of 64-bit Linux `CMSG_ALIGN` (`sizeof(size_t)` = 8).
pub const CMSG_ALIGN_SIZE: usize = 8;

/// Round `len` up to the next 8-byte `CMSG_ALIGN` boundary.
#[inline]
pub const fn cmsg_align(len: usize) -> usize {
    (len + (CMSG_ALIGN_SIZE - 1)) & !(CMSG_ALIGN_SIZE - 1)
}

/// Unpadded byte length of a `cmsghdr` + `data_len` payload (`CMSG_LEN(data_len)`).
#[inline]
pub const fn cmsg_len(data_len: usize) -> usize {
    cmsg_align(CMSG_HDR_LEN) + data_len
}

/// Total aligned buffer space occupied by a `cmsghdr` + `data_len` payload (`CMSG_SPACE(data_len)`).
#[inline]
pub const fn cmsg_space(data_len: usize) -> usize {
    cmsg_align(CMSG_HDR_LEN) + cmsg_align(data_len)
}

/// Raw 16-byte Linux 64-bit `struct cmsghdr`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxCmsgHdr {
    pub cmsg_len: u64,
    pub cmsg_level: i32,
    pub cmsg_type: i32,
}

impl LinuxCmsgHdr {
    pub const WIRE_LEN: usize = CMSG_HDR_LEN;

    pub fn decode(bytes: &[u8]) -> Result<Self, Errno> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            cmsg_len: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
            cmsg_level: i32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            cmsg_type: i32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        })
    }

    pub fn encode(self) -> [u8; Self::WIRE_LEN] {
        let mut out = [0u8; Self::WIRE_LEN];
        out[0..8].copy_from_slice(&self.cmsg_len.to_le_bytes());
        out[8..12].copy_from_slice(&self.cmsg_level.to_le_bytes());
        out[12..16].copy_from_slice(&self.cmsg_type.to_le_bytes());
        out
    }
}

/// Decoded ancillary socket control message (`SOL_SOCKET` `SCM_RIGHTS` / `SCM_CREDENTIALS` or raw).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinuxCmsg {
    /// `SOL_SOCKET` / `SCM_RIGHTS`: array of guest file descriptors (at most `SCM_MAX_FD = 253`).
    Rights(Vec<i32>),
    /// `SOL_SOCKET` / `SCM_CREDENTIALS`: `struct ucred { pid, uid, gid }` (12 B).
    Credentials(PeerCredentials),
    /// Any other `(level, type, data)` control message.
    Raw {
        level: i32,
        cmsg_type: i32,
        data: Vec<u8>,
    },
}

/// Decode a guest `msg_control` buffer into a sequence of [`LinuxCmsg`] records.
///
/// Validates `cmsg_len >= 16`, bounds checks against `buf.len()`, enforces `SCM_MAX_FD` (253),
/// and advances by 8-byte `CMSG_ALIGN`.
pub fn decode_cmsgs(buf: &[u8]) -> Result<Vec<LinuxCmsg>, Errno> {
    if buf.is_empty() {
        return Ok(Vec::new());
    }
    if buf.len() < CMSG_HDR_LEN {
        return Err(Errno::EINVAL);
    }

    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut total_rights = 0usize;

    while offset < buf.len() {
        let rem = buf.len() - offset;
        if rem < CMSG_HDR_LEN {
            break;
        }
        let hdr = LinuxCmsgHdr::decode(&buf[offset..])?;
        let clen = usize::try_from(hdr.cmsg_len).map_err(|_| Errno::EINVAL)?;
        if clen < CMSG_HDR_LEN || clen > rem {
            return Err(Errno::EINVAL);
        }
        let payload = &buf[offset + CMSG_HDR_LEN..offset + clen];

        match (hdr.cmsg_level, hdr.cmsg_type) {
            (SOL_SOCKET, SCM_RIGHTS) => {
                if !payload.len().is_multiple_of(4) {
                    return Err(Errno::EINVAL);
                }
                let count = payload.len() / 4;
                total_rights = total_rights.saturating_add(count);
                if total_rights > SCM_MAX_FD {
                    return Err(Errno::EINVAL);
                }
                let mut fds = Vec::with_capacity(count);
                for chunk in payload.as_chunks::<4>().0 {
                    fds.push(i32::from_le_bytes(*chunk));
                }
                out.push(LinuxCmsg::Rights(fds));
            }
            (SOL_SOCKET, SCM_CREDENTIALS) => {
                if payload.len() != PeerCredentials::WIRE_LEN {
                    return Err(Errno::EINVAL);
                }
                out.push(LinuxCmsg::Credentials(PeerCredentials::from_le_bytes(
                    payload,
                )?));
            }
            _ => {
                out.push(LinuxCmsg::Raw {
                    level: hdr.cmsg_level,
                    cmsg_type: hdr.cmsg_type,
                    data: payload.to_vec(),
                });
            }
        }

        let step = cmsg_align(clen);
        if step == 0 {
            return Err(Errno::EINVAL);
        }
        offset = match offset.checked_add(step) {
            Some(next) => next,
            None => break,
        };
    }

    Ok(out)
}

/// Encode `cmsgs` into a Linux `msg_control` buffer bounded by `max_len` bytes.
///
/// Returns `(encoded_bytes, truncated)` where `truncated == true` signals the caller
/// to set `MSG_CTRUNC` in `msghdr.msg_flags`.
pub fn encode_cmsgs(cmsgs: &[LinuxCmsg], max_len: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;

    for cmsg in cmsgs {
        let remaining = max_len.saturating_sub(out.len());
        match cmsg {
            LinuxCmsg::Rights(fds) => {
                if fds.is_empty() {
                    continue;
                }
                if remaining < CMSG_HDR_LEN + 4 {
                    truncated = true;
                    continue;
                }
                let max_fds = (remaining - CMSG_HDR_LEN) / 4;
                let count = fds.len().min(max_fds);
                if count < fds.len() {
                    truncated = true;
                }
                let data_len = count * 4;
                let clen = cmsg_len(data_len);
                let hdr = LinuxCmsgHdr {
                    cmsg_len: clen as u64,
                    cmsg_level: SOL_SOCKET,
                    cmsg_type: SCM_RIGHTS,
                };
                out.extend_from_slice(&hdr.encode());
                for &fd in &fds[..count] {
                    out.extend_from_slice(&fd.to_le_bytes());
                }
                let target_padded = (out.len() - clen + cmsg_align(clen)).min(max_len);
                out.resize(target_padded, 0);
            }
            LinuxCmsg::Credentials(creds) => {
                if remaining < CMSG_HDR_LEN {
                    truncated = true;
                    continue;
                }
                let clen = cmsg_len(PeerCredentials::WIRE_LEN);
                let cred_bytes = creds.to_le_bytes();
                if remaining < clen {
                    truncated = true;
                    let data_copy = remaining - CMSG_HDR_LEN;
                    let hdr = LinuxCmsgHdr {
                        cmsg_len: remaining as u64,
                        cmsg_level: SOL_SOCKET,
                        cmsg_type: SCM_CREDENTIALS,
                    };
                    out.extend_from_slice(&hdr.encode());
                    out.extend_from_slice(&cred_bytes[..data_copy]);
                    continue;
                }
                let hdr = LinuxCmsgHdr {
                    cmsg_len: clen as u64,
                    cmsg_level: SOL_SOCKET,
                    cmsg_type: SCM_CREDENTIALS,
                };
                out.extend_from_slice(&hdr.encode());
                out.extend_from_slice(&cred_bytes);
                let target_padded = (out.len() - clen + cmsg_align(clen)).min(max_len);
                out.resize(target_padded, 0);
            }
            LinuxCmsg::Raw {
                level,
                cmsg_type,
                data,
            } => {
                if remaining < CMSG_HDR_LEN {
                    truncated = true;
                    continue;
                }
                let clen = cmsg_len(data.len());
                if remaining < clen {
                    truncated = true;
                    let data_copy = remaining - CMSG_HDR_LEN;
                    let hdr = LinuxCmsgHdr {
                        cmsg_len: remaining as u64,
                        cmsg_level: *level,
                        cmsg_type: *cmsg_type,
                    };
                    out.extend_from_slice(&hdr.encode());
                    out.extend_from_slice(&data[..data_copy]);
                    continue;
                }
                let hdr = LinuxCmsgHdr {
                    cmsg_len: clen as u64,
                    cmsg_level: *level,
                    cmsg_type: *cmsg_type,
                };
                out.extend_from_slice(&hdr.encode());
                out.extend_from_slice(data);
                let target_padded = (out.len() - clen + cmsg_align(clen)).min(max_len);
                out.resize(target_padded, 0);
            }
        }
    }

    (out, truncated)
}

/// Compute the maximum number of `SCM_RIGHTS` FDs that fit into a guest `msg_control`
/// buffer of `buf_len` bytes (accounting for an `SCM_CREDENTIALS` header if `with_creds` is set).
#[inline]
pub const fn max_rights_for_cmsg_buf(buf_len: usize, with_creds: bool) -> usize {
    let creds_space = if with_creds {
        cmsg_space(PeerCredentials::WIRE_LEN)
    } else {
        0
    };
    let rem = buf_len.saturating_sub(creds_space);
    if rem < CMSG_HDR_LEN + 4 {
        return 0;
    }
    let count = (rem - CMSG_HDR_LEN) / 4;
    if count > SCM_MAX_FD {
        SCM_MAX_FD
    } else {
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_roundtrip_is_lossless() {
        for raw in [1, 2, 9, 11, 22, 32, 88, 95, 98, 104, 107, 111, 115] {
            let e = Errno(raw);
            let abi = net_errno_to_abi(e);
            assert_eq!(abi.0, raw);
            assert_eq!(abi_errno_to_net(abi), e);
        }
    }

    #[test]
    fn sock_type_and_accept4_flag_decoding() {
        let d = decode_sock_type(crate::abi::SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC).unwrap();
        assert_eq!(d.sock_type, crate::abi::SOCK_STREAM);
        assert!(d.nonblock);
        assert!(d.cloexec);

        let d2 = decode_sock_type(crate::abi::SOCK_DGRAM).unwrap();
        assert_eq!(d2.sock_type, crate::abi::SOCK_DGRAM);
        assert!(!d2.nonblock);
        assert!(!d2.cloexec);

        assert_eq!(
            decode_sock_type(crate::abi::SOCK_STREAM | 0x100),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            decode_accept4_flags(SOCK_NONBLOCK | SOCK_CLOEXEC),
            Ok((true, true))
        );
        assert_eq!(decode_accept4_flags(0x40), Err(Errno::EINVAL));
    }

    #[test]
    fn sockaddr_roundtrip_and_truncation() {
        let v4 = LinuxSockAddr::Inet(Ipv4Addr::new(10, 20, 30, 40), 8080);
        let (bytes, full_len) = encode_sockaddr(&v4, 128);
        assert_eq!(full_len, 16);
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[2..4], &8080u16.to_be_bytes());
        assert_eq!(decode_sockaddr(&bytes).unwrap(), v4);

        // Truncated output preserves full untruncated socklen_t!
        let (trunc, trunc_full) = encode_sockaddr(&v4, 6);
        assert_eq!(trunc.len(), 6);
        assert_eq!(trunc_full, 16);

        let v6 = LinuxSockAddr::Inet6(
            Ipv6Addr::new(0xfd00, 0x7276, 0, 0, 0, 0, 0, 1),
            443,
            0x12345,
            2,
        );
        let (b6, l6) = encode_sockaddr(&v6, 128);
        assert_eq!(l6, 28);
        assert_eq!(b6.len(), 28);
        assert_eq!(decode_sockaddr(&b6).unwrap(), v6);

        let un_unbound = LinuxSockAddr::Unix(UnixAddr::Unbound);
        let (bu, lu) = encode_sockaddr(&un_unbound, 128);
        assert_eq!(lu, 2);
        assert_eq!(decode_sockaddr(&bu).unwrap(), un_unbound);

        let un_path = LinuxSockAddr::Unix(UnixAddr::pathname(b"/var/run/test.sock").unwrap());
        let (bp, lp) = encode_sockaddr(&un_path, 128);
        assert_eq!(lp as usize, 2 + b"/var/run/test.sock".len() + 1);
        assert_eq!(*bp.last().unwrap(), 0);
        assert_eq!(decode_sockaddr(&bp).unwrap(), un_path);

        let un_abs = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"my\0abs").unwrap());
        let (ba, la) = encode_sockaddr(&un_abs, 128);
        assert_eq!(la as usize, 3 + b"my\0abs".len());
        assert_eq!(ba[2], 0);
        assert_eq!(decode_sockaddr(&ba).unwrap(), un_abs);

        let nl = LinuxSockAddr::Netlink {
            pid: 4242,
            groups: 0x15,
        };
        let (bn, ln) = encode_sockaddr(&nl, 128);
        assert_eq!(ln, 12);
        assert_eq!(decode_sockaddr(&bn).unwrap(), nl);
    }

    #[test]
    fn iovec_msghdr_and_cmsg_roundtrip() {
        let iov = LinuxIovec {
            iov_base: 0x0000_7fff_1234_5000,
            iov_len: 4096,
        };
        assert_eq!(LinuxIovec::decode(&iov.encode()).unwrap(), iov);

        let mh = LinuxMsgHdr {
            msg_name: 0x1000,
            msg_namelen: 16,
            msg_iov: 0x2000,
            msg_iovlen: 2,
            msg_control: 0x3000,
            msg_controllen: 64,
            msg_flags: 0x40,
        };
        let mh_bytes = mh.encode();
        assert_eq!(mh_bytes.len(), 56);
        assert_eq!(LinuxMsgHdr::decode(&mh_bytes).unwrap(), mh);

        let creds = PeerCredentials::new(123, 1000, 1000);
        let cmsgs = vec![
            LinuxCmsg::Rights(vec![3, 4, 7]),
            LinuxCmsg::Credentials(creds),
        ];
        // Rights(3 fds): hdr(16) + 12 = 28 -> aligned 32. Creds(12 B): hdr(16) + 12 = 28 -> aligned 32. Total = 64.
        let (encoded, truncated) = encode_cmsgs(&cmsgs, 128);
        assert!(!truncated);
        assert_eq!(encoded.len(), 64);
        assert_eq!(decode_cmsgs(&encoded).unwrap(), cmsgs);

        // Tight buffer truncates cleanly and reports truncated == true.
        let (short, was_trunc) = encode_cmsgs(&cmsgs, 24);
        assert!(was_trunc);
        assert_eq!(
            decode_cmsgs(&short).unwrap(),
            vec![LinuxCmsg::Rights(vec![3, 4])]
        );

        // Partial Credentials truncation (CMSG_HDR_LEN <= remaining < 28) matches Linux `put_cmsg`:
        // writes truncated cmsghdr with cmsg_len == remaining + partial payload and sets MSG_CTRUNC.
        let (partial_cred, cred_trunc) = encode_cmsgs(&[LinuxCmsg::Credentials(creds)], 20);
        assert!(cred_trunc);
        assert_eq!(partial_cred.len(), 20);
        let hdr = LinuxCmsgHdr::decode(&partial_cred).unwrap();
        assert_eq!(hdr.cmsg_len, 20);
        assert_eq!(hdr.cmsg_level, SOL_SOCKET);
        assert_eq!(hdr.cmsg_type, SCM_CREDENTIALS);
        assert_eq!(&partial_cred[16..20], &123i32.to_le_bytes());

        // Partial Raw truncation similarly writes truncated cmsghdr + prefix bytes.
        let raw_cmsg = LinuxCmsg::Raw {
            level: 41,
            cmsg_type: 50,
            data: vec![0xAA; 20],
        };
        let (partial_raw, raw_trunc) = encode_cmsgs(&[raw_cmsg], 24);
        assert!(raw_trunc);
        assert_eq!(partial_raw.len(), 24);
        let rhdr = LinuxCmsgHdr::decode(&partial_raw).unwrap();
        assert_eq!(rhdr.cmsg_len, 24);
        assert_eq!(rhdr.cmsg_level, 41);
        assert_eq!(rhdr.cmsg_type, 50);
        assert_eq!(&partial_raw[16..24], &[0xAA; 8]);
    }
}
