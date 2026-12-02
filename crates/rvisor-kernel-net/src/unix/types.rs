//! Core plain-data types and VFS seam traits for Unix domain sockets (`AF_UNIX`).

use std::collections::VecDeque;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_UNIX, EndpointId, FdHandle, MsgFlags, PeerCredentials, SOCK_DGRAM, SOCK_SEQPACKET,
    SOCK_STREAM, net_errno,
};
use crate::sockopt::{SocketOptions, SockoptTarget};

/// Maximum Linux `sun_path` byte length (`sizeof(sockaddr_un.sun_path)` = 108).
pub const UNIX_PATH_MAX: usize = 108;

/// Maximum Linux `listen(2)` backlog cap (`SOMAXCONN` default 4096).
pub const UNIX_MAX_BACKLOG: usize = 4096;

/// Maximum queued datagrams per unconnected/connected `SOCK_DGRAM` endpoint (`max_dgram_qlen`).
pub const UNIX_MAX_DGRAM_QLEN: usize = 512;

/// Supported `AF_UNIX` socket types.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum UnixSockType {
    Stream,
    Dgram,
    SeqPacket,
}

impl UnixSockType {
    pub const fn from_raw(raw: i32) -> Result<Self, Errno> {
        match raw {
            SOCK_STREAM => Ok(Self::Stream),
            SOCK_DGRAM => Ok(Self::Dgram),
            SOCK_SEQPACKET => Ok(Self::SeqPacket),
            _ => Err(net_errno::ESOCKTNOSUPPORT),
        }
    }

    pub const fn to_raw(self) -> i32 {
        match self {
            Self::Stream => SOCK_STREAM,
            Self::Dgram => SOCK_DGRAM,
            Self::SeqPacket => SOCK_SEQPACKET,
        }
    }

    pub const fn is_connection_oriented(self) -> bool {
        matches!(self, Self::Stream | Self::SeqPacket)
    }

    pub const fn preserves_boundaries(self) -> bool {
        matches!(self, Self::Dgram | Self::SeqPacket)
    }
}

/// `AF_UNIX` address modes: unbound, abstract namespace (`\0...`), or filesystem pathname.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum UnixAddr {
    #[default]
    Unbound,
    /// Abstract namespace name (stored WITHOUT the leading NUL byte).
    Abstract(Vec<u8>),
    /// Filesystem pathname (stored WITHOUT trailing NUL).
    Pathname(Vec<u8>),
}

impl UnixAddr {
    pub fn abstract_name(name: impl AsRef<[u8]>) -> Result<Self, Errno> {
        let bytes = name.as_ref();
        if bytes.is_empty() || bytes.len() > UNIX_PATH_MAX - 1 {
            return Err(Errno::EINVAL);
        }
        Ok(Self::Abstract(bytes.to_vec()))
    }

    pub fn pathname(path: impl AsRef<[u8]>) -> Result<Self, Errno> {
        let bytes = path.as_ref();
        if bytes.is_empty() || bytes.len() >= UNIX_PATH_MAX || bytes.contains(&0) {
            return Err(Errno::EINVAL);
        }
        Ok(Self::Pathname(bytes.to_vec()))
    }

    pub fn is_unbound(&self) -> bool {
        matches!(self, Self::Unbound)
    }
}

/// Narrow VFS seam for filesystem-bound `AF_UNIX` socket inodes.
///
/// `rvisor-kernel-fs` can implement this trait to back `UnixAddr::Pathname`
/// bindings with real VFS socket inodes. When no hook is installed, [`super::UnixTable`]
/// uses its built-in in-memory path table so T3 works standalone.
///
/// Invoked strictly OUTSIDE all endpoint slot locks (respecting `LockLevel::DentryRow < PipeOrSocket`).
pub trait UnixPathHook: Send + Sync {
    fn bind_path(&self, path: &[u8], endpoint: EndpointId) -> Result<(), Errno>;
    fn lookup_path(&self, path: &[u8]) -> Result<EndpointId, Errno>;
    fn unbind_path(&self, path: &[u8], endpoint: EndpointId);
}

/// Ancillary control data passed to `sendmsg`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SendControl {
    pub rights: Vec<FdHandle>,
    pub creds: Option<PeerCredentials>,
}

/// Result of `recvmsg`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecvOutput {
    pub bytes: usize,
    pub flags: MsgFlags,
    pub src_addr: UnixAddr,
    pub rights: Vec<FdHandle>,
    pub creds: Option<PeerCredentials>,
}

/// Options controlling `recvmsg` ancillary reception limits.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RecvControlLimit {
    /// Maximum number of `SCM_RIGHTS` file descriptors the caller's cmsg buffer can accept.
    pub max_rights: usize,
}

impl Default for RecvControlLimit {
    fn default() -> Self {
        Self {
            max_rights: crate::abi::SCM_MAX_FD,
        }
    }
}

/// Summary row for `/proc/net/unix` formatting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnixProcEntry {
    pub id: EndpointId,
    pub ref_count: u32,
    pub protocol: u32,
    /// Socket flags (`0x0001_0000` = `SO_ACCEPTCON` when listening).
    pub flags: u32,
    pub sock_type: u16,
    /// Linux `socket_state` (`1` = `SS_UNCONNECTED`, `3` = `SS_CONNECTED`).
    pub state: u8,
    pub inode: u64,
    pub local_addr: UnixAddr,
}

/// Snapshot of an endpoint's three explicit reference counts (for diagnostics and GC tests).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UnixRefCounts {
    /// Open file descriptor table references (decremented by `close`).
    pub fd_refs: u32,
    /// In-flight references queued in Unix receive buffers or listener accept queues.
    pub inflight_refs: u32,
    /// Active pins held by tasks executing or blocked in syscalls (e.g. `recvmsg`, Hazard O:D11.4).
    pub blocker_pins: u32,
}

impl UnixRefCounts {
    pub const fn total(self) -> u32 {
        self.fd_refs
            .saturating_add(self.inflight_refs)
            .saturating_add(self.blocker_pins)
    }

    pub const fn is_externally_rooted(self) -> bool {
        self.fd_refs > 0 || self.blocker_pins > 0
    }
}

/// Single queued message/chunk inside a Unix socket's receive queue.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnixMessage {
    pub data: Vec<u8>,
    pub offset: usize,
    pub rights: Vec<FdHandle>,
    pub creds: Option<PeerCredentials>,
    pub sender_addr: UnixAddr,
}

impl UnixMessage {
    pub fn unread_len(&self) -> usize {
        self.data.len().saturating_sub(self.offset)
    }

    pub fn unread_slice(&self) -> &[u8] {
        &self.data[self.offset..]
    }
}

/// Connection lifecycle state of a Unix endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum UnixConnState {
    Unconnected,
    Listening {
        backlog: usize,
        accept_queue: VecDeque<EndpointId>,
    },
    Connected {
        peer: EndpointId,
    },
}

/// Plain-data Unix socket endpoint row stored in [`super::UnixTable`].
#[derive(Clone, Debug)]
pub(crate) struct UnixEndpoint {
    pub sock_type: UnixSockType,
    pub state: UnixConnState,
    pub local_addr: UnixAddr,
    pub creator_creds: PeerCredentials,
    pub listen_creds: Option<PeerCredentials>,
    pub peer_creds: Option<PeerCredentials>,
    pub refs: UnixRefCounts,
    pub shut_rd: bool,
    pub shut_wr: bool,
    pub peer_shut_wr: bool,
    pub peer_closed: bool,
    pub peer_reset: bool,
    pub recv_queue: VecDeque<UnixMessage>,
    pub recv_bytes: usize,
    pub options: SocketOptions,
    /// Backing `FileDescription` `(index, generation)` when created through the VFS seam
    /// (`None` for unaccepted embryos in a listener's `accept_queue` and standalone table tests).
    pub file_desc: Option<(u32, u32)>,
    /// `(collection_id, graph_gen)` recorded when a VFS GC pass rescues this candidate,
    /// allowing the trigger filter to skip redundant scans when no graph edge has changed
    /// and no newer collection has run.
    pub gc_rescue_stamp: Option<(u64, u64)>,
    /// Single-slot recycled buffer for zero-allocation steady-state `SOCK_STREAM` I/O.
    pub recycled_buf: Option<Vec<u8>>,
}

impl UnixEndpoint {
    pub fn new(sock_type: UnixSockType, creator_creds: PeerCredentials, fd_refs: u32) -> Self {
        Self {
            sock_type,
            state: UnixConnState::Unconnected,
            local_addr: UnixAddr::Unbound,
            creator_creds,
            listen_creds: None,
            peer_creds: None,
            refs: UnixRefCounts {
                fd_refs,
                inflight_refs: 0,
                blocker_pins: 0,
            },
            shut_rd: false,
            shut_wr: false,
            peer_shut_wr: false,
            peer_closed: false,
            peer_reset: false,
            recv_queue: VecDeque::new(),
            recv_bytes: 0,
            options: SocketOptions::default(),
            file_desc: None,
            gc_rescue_stamp: None,
            recycled_buf: None,
        }
    }

    pub fn connected_peer(&self) -> Option<EndpointId> {
        match self.state {
            UnixConnState::Connected { peer } => Some(peer),
            _ => None,
        }
    }

    pub fn is_listening(&self) -> bool {
        matches!(self.state, UnixConnState::Listening { .. })
    }

    pub fn recv_buf_limit(&self) -> usize {
        self.options.rcvbuf as usize
    }

    pub fn take_reusable_buf(&mut self, cap_hint: usize) -> Vec<u8> {
        if let Some(mut buf) = self.recycled_buf.take() {
            buf.clear();
            if buf.capacity() < cap_hint {
                buf.reserve(cap_hint - buf.capacity());
            }
            buf
        } else {
            Vec::with_capacity(cap_hint)
        }
    }

    pub fn recycle_buf(&mut self, mut buf: Vec<u8>) {
        // Only retain reasonably sized buffers so spikes do not pin excessive RAM.
        if buf.capacity() > 0 && buf.capacity() <= 512 * 1024 {
            buf.clear();
            let replace = match &self.recycled_buf {
                None => true,
                Some(existing) => buf.capacity() >= existing.capacity(),
            };
            if replace {
                self.recycled_buf = Some(buf);
            }
        }
    }
}

impl SockoptTarget for UnixEndpoint {
    fn domain(&self) -> i32 {
        AF_UNIX as i32
    }

    fn sock_type(&self) -> i32 {
        self.sock_type.to_raw()
    }

    fn protocol(&self) -> i32 {
        0
    }

    fn is_listening(&self) -> bool {
        UnixEndpoint::is_listening(self)
    }

    fn peer_credentials(&self) -> Option<PeerCredentials> {
        self.peer_creds.or(self.listen_creds)
    }

    fn options(&self) -> &SocketOptions {
        &self.options
    }

    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.options
    }
}
