//! Linux socket ABI constants, error codes, and narrow kernel-seam types.
//!
//! These types define the plain-data boundary between `rvisor-kernel-net` and
//! sibling kernel crates (`rvisor-kernel-table`, `rvisor-kernel-fs`,
//! `rvisor-kernel-task`, `rvisor-kernel-sys`) without introducing upward
//! dependencies or `Arc<Mutex<_>>` reference cycles.

use core::fmt;
use core::ops::{BitAnd, BitOr, BitOrAssign};

use rvisor_kernel_abi::errno::Errno;

/// Linux socket-specific `Errno` constants from `include/uapi/asm-generic/errno.h`.
///
/// Defined locally on top of [`Errno`] so `rvisor-kernel-net` works without
/// modifying `rvisor-kernel-abi`.
pub mod net_errno {
    use rvisor_kernel_abi::errno::Errno;

    pub const ENOMSG: Errno = Errno(42);
    pub const ENOTSOCK: Errno = Errno(88);
    pub const EDESTADDRREQ: Errno = Errno(89);
    pub const EMSGSIZE: Errno = Errno(90);
    pub const EPROTOTYPE: Errno = Errno(91);
    pub const ENOPROTOOPT: Errno = Errno(92);
    pub const EPROTONOSUPPORT: Errno = Errno(93);
    pub const ESOCKTNOSUPPORT: Errno = Errno(94);
    pub const EOPNOTSUPP: Errno = Errno(95);
    pub const EAFNOSUPPORT: Errno = Errno(97);
    pub const EADDRINUSE: Errno = Errno(98);
    pub const EADDRNOTAVAIL: Errno = Errno(99);
    pub const ENETDOWN: Errno = Errno(100);
    pub const ENETUNREACH: Errno = Errno(101);
    pub const ECONNABORTED: Errno = Errno(103);
    pub const ECONNRESET: Errno = Errno(104);
    pub const ENOBUFS: Errno = Errno(105);
    pub const EISCONN: Errno = Errno(106);
    pub const ENOTCONN: Errno = Errno(107);
    pub const ESHUTDOWN: Errno = Errno(108);
    pub const ETOOMANYREFS: Errno = Errno(109);
    pub const ECONNREFUSED: Errno = Errno(111);
    pub const EHOSTUNREACH: Errno = Errno(113);
    pub const EALREADY: Errno = Errno(114);
    pub const EINPROGRESS: Errno = Errno(115);
}

// Address families (`include/linux/socket.h`).
pub const AF_UNSPEC: u16 = 0;
pub const AF_UNIX: u16 = 1;
pub const AF_INET: u16 = 2;
pub const AF_INET6: u16 = 10;
pub const AF_NETLINK: u16 = 16;

// Socket types (`include/linux/net.h`).
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOCK_RAW: i32 = 3;
pub const SOCK_SEQPACKET: i32 = 5;

// Protocol numbers (`include/uapi/linux/in.h`, `asm-generic/socket.h`).
pub const SOL_SOCKET: i32 = 1;
pub const IPPROTO_IP: i32 = 0;
pub const IPPROTO_TCP: i32 = 6;
pub const IPPROTO_UDP: i32 = 17;
pub const IPPROTO_IPV6: i32 = 41;

// Ancillary message types (`include/linux/socket.h`).
pub const SCM_RIGHTS: i32 = 1;
pub const SCM_CREDENTIALS: i32 = 2;

/// Linux `SCM_MAX_FD` cap on file descriptors passed in a single `SCM_RIGHTS` message.
pub const SCM_MAX_FD: usize = 253;

// Shutdown modes (`include/linux/net.h`).
pub const SHUT_RD: i32 = 0;
pub const SHUT_WR: i32 = 1;
pub const SHUT_RDWR: i32 = 2;

/// Direction argument to `shutdown(2)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ShutdownHow {
    Read,
    Write,
    Both,
}

impl ShutdownHow {
    /// Decode a raw Linux `SHUT_*` integer.
    pub const fn from_raw(how: i32) -> Result<Self, Errno> {
        match how {
            SHUT_RD => Ok(Self::Read),
            SHUT_WR => Ok(Self::Write),
            SHUT_RDWR => Ok(Self::Both),
            _ => Err(Errno::EINVAL),
        }
    }

    pub const fn shuts_read(self) -> bool {
        matches!(self, Self::Read | Self::Both)
    }

    pub const fn shuts_write(self) -> bool {
        matches!(self, Self::Write | Self::Both)
    }
}

/// Linux `MSG_*` bitflags for `sendmsg` / `recvmsg`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct MsgFlags(pub u32);

impl MsgFlags {
    pub const EMPTY: Self = Self(0);
    pub const OOB: Self = Self(0x0001);
    pub const PEEK: Self = Self(0x0002);
    pub const DONTROUTE: Self = Self(0x0004);
    pub const CTRUNC: Self = Self(0x0008);
    pub const TRUNC: Self = Self(0x0020);
    pub const DONTWAIT: Self = Self(0x0040);
    pub const EOR: Self = Self(0x0080);
    pub const WAITALL: Self = Self(0x0100);
    pub const NOSIGNAL: Self = Self(0x4000);
    pub const CMSG_CLOEXEC: Self = Self(0x4000_0000);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for MsgFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for MsgFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for MsgFlags {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Linux `POLL*` readiness bitmask returned by `poll_readiness` and wake events.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct Readiness(pub u32);

impl Readiness {
    pub const EMPTY: Self = Self(0);
    pub const IN: Self = Self(0x0001);
    pub const PRI: Self = Self(0x0002);
    pub const OUT: Self = Self(0x0004);
    pub const ERR: Self = Self(0x0008);
    pub const HUP: Self = Self(0x0010);
    pub const NVAL: Self = Self(0x0020);
    pub const RDHUP: Self = Self(0x2000);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for Readiness {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Readiness {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Readiness {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Monotonic sandbox generation epoch bumped on every clone (not on resume).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[repr(transparent)]
pub struct SandboxEpoch(pub u64);

impl SandboxEpoch {
    pub const INITIAL: Self = Self(0);

    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Linux `struct ucred` (12 bytes LE) used by `SO_PEERCRED` and `SCM_CREDENTIALS`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct PeerCredentials {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

impl PeerCredentials {
    pub const WIRE_LEN: usize = 12;

    pub const fn new(pid: i32, uid: u32, gid: u32) -> Self {
        Self { pid, uid, gid }
    }

    /// Credentials reported for an unconnected or anonymous peer (`pid=0, uid=65534, gid=65534`).
    pub const fn nobody() -> Self {
        Self {
            pid: 0,
            uid: 65534,
            gid: 65534,
        }
    }

    pub fn to_le_bytes(self) -> [u8; Self::WIRE_LEN] {
        let mut buf = [0u8; Self::WIRE_LEN];
        buf[0..4].copy_from_slice(&self.pid.to_le_bytes());
        buf[4..8].copy_from_slice(&self.uid.to_le_bytes());
        buf[8..12].copy_from_slice(&self.gid.to_le_bytes());
        buf
    }

    pub fn from_le_bytes(bytes: &[u8]) -> Result<Self, Errno> {
        if bytes.len() < Self::WIRE_LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            pid: i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            uid: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            gid: u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        })
    }
}

/// Generational handle to a Unix socket endpoint row in [`crate::unix::UnixTable`].
///
/// Matches the 8-byte `(index, generation)` handle shape of `rvisor-kernel-table`.
/// Odd generations denote live slots; even generations denote free/dead slots.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct EndpointId {
    pub index: u32,
    pub generation: u32,
}

impl EndpointId {
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }

    /// Derive a globally unique, immutable [`WaitToken`] without acquiring any lock.
    pub const fn wait_token(self) -> WaitToken {
        WaitToken(((self.generation as u64) << 32) | (self.index as u64))
    }

    pub fn to_le_bytes(self) -> [u8; 8] {
        let mut buf = [0u8; 8];
        buf[0..4].copy_from_slice(&self.index.to_le_bytes());
        buf[4..8].copy_from_slice(&self.generation.to_le_bytes());
        buf
    }

    pub fn from_le_bytes(bytes: [u8; 8]) -> Self {
        Self {
            index: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            generation: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        }
    }
}

impl fmt::Debug for EndpointId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointId({}:g{})", self.index, self.generation)
    }
}

/// Plain-data generational handle to an open file description in flight via `SCM_RIGHTS`.
///
/// Mirrors `Handle<FileDescription>` from `rvisor-kernel-table`. When the open
/// file description backs a Unix domain socket, `unix_endpoint` carries its
/// [`EndpointId`] so the in-flight cycle collector can trace ownership edges
/// without reaching upward into `rvisor-kernel-fs`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct FdHandle {
    pub index: u32,
    pub generation: u32,
    pub unix_endpoint: Option<EndpointId>,
}

impl FdHandle {
    /// Construct a handle for a non-Unix open file description (file, pipe, eventfd, TCP socket, etc.).
    pub const fn foreign(index: u32, generation: u32) -> Self {
        Self {
            index,
            generation,
            unix_endpoint: None,
        }
    }

    /// Construct a handle for an open file description backed by a Unix socket endpoint.
    pub const fn unix(endpoint: EndpointId) -> Self {
        Self {
            index: endpoint.index,
            generation: endpoint.generation,
            unix_endpoint: Some(endpoint),
        }
    }

    /// Construct a Unix socket FD handle with an explicit `FileDescription` table handle.
    pub const fn unix_with_file_desc(index: u32, generation: u32, endpoint: EndpointId) -> Self {
        Self {
            index,
            generation,
            unix_endpoint: Some(endpoint),
        }
    }

    pub const fn is_unix_socket(self) -> bool {
        self.unix_endpoint.is_some()
    }
}

/// Opaque identity of a wait queue attached to a socket.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct WaitToken(pub u64);

/// A wake notification queued while holding socket locks and delivered after unlock.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WakeEvent {
    pub token: WaitToken,
    pub readiness: Readiness,
}

/// Seam for waking tasks or epoll watchers after all socket locks have been dropped.
pub trait WaitNotifier {
    fn notify(&self, token: WaitToken, readiness: Readiness);
}

/// Seam for dropping foreign open file description references outside all socket locks.
pub trait FdReleaser {
    fn release_fd(&self, fd: FdHandle);
}

/// Actions accumulated under socket locks that MUST execute only after all locks are released.
///
/// Eliminates callback-under-lock inversions and recursive FD teardown deadlocks.
#[derive(Debug, Default)]
pub struct DeferredActions {
    pub wakes: Vec<WakeEvent>,
    pub released_fds: Vec<FdHandle>,
}

impl DeferredActions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_wake(&mut self, token: WaitToken, readiness: Readiness) {
        if !readiness.is_empty() {
            self.wakes.push(WakeEvent { token, readiness });
        }
    }

    pub fn push_release_fd(&mut self, fd: FdHandle) {
        self.released_fds.push(fd);
    }

    pub fn extend(&mut self, mut other: Self) {
        self.wakes.append(&mut other.wakes);
        self.released_fds.append(&mut other.released_fds);
    }

    pub fn is_empty(&self) -> bool {
        self.wakes.is_empty() && self.released_fds.is_empty()
    }

    pub fn clear(&mut self) {
        self.wakes.clear();
        self.released_fds.clear();
    }

    /// Execute and drain all deferred wakes and foreign FD releases.
    ///
    /// Callers MUST invoke this with no endpoint, queue, or table lock held.
    pub fn execute(
        &mut self,
        notifier: Option<&dyn WaitNotifier>,
        releaser: Option<&dyn FdReleaser>,
    ) {
        if let Some(n) = notifier {
            for wake in self.wakes.drain(..) {
                n.notify(wake.token, wake.readiness);
            }
        } else {
            self.wakes.clear();
        }

        if let Some(r) = releaser {
            for fd in self.released_fds.drain(..) {
                r.release_fd(fd);
            }
        } else {
            self.released_fds.clear();
        }
    }
}

/// Error returned when decoding a binary snapshot fails.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotError {
    BadMagic,
    UnsupportedVersion(u32),
    UnexpectedEof,
    InvalidData(&'static str),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => write!(f, "invalid snapshot magic header"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported snapshot version {v}"),
            Self::UnexpectedEof => write!(f, "unexpected end of snapshot buffer"),
            Self::InvalidData(msg) => write!(f, "invalid snapshot data: {msg}"),
        }
    }
}

impl std::error::Error for SnapshotError {}
