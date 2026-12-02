//! Plain-data snapshot, deterministic binary codec, Resume, and Clone for [`UnixTable`].
//!
//! Connected Unix socket pairs, queued payloads, ancillary `SCM_RIGHTS` / `SCM_CREDENTIALS`,
//! listening backlogs, and abstract/pathname bindings all survive BOTH Resume and Clone
//! (unlike TCP sockets, which reset on Clone).

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

use crate::abi::{EndpointId, FdHandle, PeerCredentials, SandboxEpoch, SnapshotError};
use crate::sockopt::{
    Linger, MAX_SO_BUF, MIN_SO_RCVBUF, MIN_SO_SNDBUF, SocketOptions, SocketTimeout,
};
use crate::unix::types::{
    UNIX_MAX_BACKLOG, UNIX_PATH_MAX, UnixAddr, UnixConnState, UnixEndpoint, UnixMessage,
    UnixRefCounts, UnixSockType,
};
use crate::unix::{Slot, UnixTable};

const UNIX_SNAP_MAGIC: [u8; 4] = *b"RVUX";
const UNIX_SNAP_VERSION: u32 = 1;
const LISTENING_ABSTRACT_MAGIC: [u8; 4] = *b"UXL1";

const UNIX_OPT_REUSE_ADDR: u16 = 1 << 0;
const UNIX_OPT_REUSE_PORT: u16 = 1 << 1;
const UNIX_OPT_BROADCAST: u16 = 1 << 2;
const UNIX_OPT_KEEPALIVE: u16 = 1 << 3;
const UNIX_OPT_PASSCRED: u16 = 1 << 4;
const UNIX_OPT_BPF_FILTER: u16 = 1 << 5;
const UNIX_OPT_NO_CHECK: u16 = 1 << 6;
const UNIX_OPT_TIMESTAMP: u16 = 1 << 7;
const UNIX_OPT_SNDBUF_LOCKED: u16 = 1 << 8;
const UNIX_OPT_RCVBUF_LOCKED: u16 = 1 << 9;
const UNIX_OPT_LINGER_ONOFF: u16 = 1 << 10;
const UNIX_OPT_VALID_MASK: u16 = (1 << 11) - 1;

/// Plain-data snapshot of a single queued message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnixMessageSnapshot {
    pub data: Vec<u8>,
    pub offset: usize,
    pub rights: Vec<FdHandle>,
    pub creds: Option<PeerCredentials>,
    pub sender_addr: UnixAddr,
}

/// Plain-data snapshot of connection state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UnixConnStateSnapshot {
    Unconnected,
    Listening {
        backlog: usize,
        accept_queue: Vec<EndpointId>,
    },
    Connected {
        peer: EndpointId,
    },
}

/// Plain-data snapshot of a single live endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnixEndpointSnapshot {
    pub sock_type: UnixSockType,
    pub state: UnixConnStateSnapshot,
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
    pub recv_queue: Vec<UnixMessageSnapshot>,
    pub options: SocketOptions,
}

/// Plain-data snapshot of one table slot (preserves exact generation even when free).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnixSlotSnapshot {
    pub generation: u32,
    pub retired: bool,
    pub endpoint: Option<UnixEndpointSnapshot>,
}

/// Complete plain-data snapshot of [`UnixTable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnixTableSnapshot {
    pub sandbox_epoch: SandboxEpoch,
    pub slots: Vec<UnixSlotSnapshot>,
    pub abstract_bindings: Vec<(Vec<u8>, EndpointId)>,
    pub path_bindings: Vec<(Vec<u8>, EndpointId)>,
}

impl UnixTable {
    /// Capture a consistent plain-data snapshot of the entire Unix socket table.
    pub fn snapshot(&self) -> UnixTableSnapshot {
        let _gc_guard = self.gc_lock.write().expect("gc_lock poisoned");

        let slot_arcs = {
            let slots = self.slots.read().expect("slots lock poisoned");
            slots.clone()
        };

        let mut slots = Vec::with_capacity(slot_arcs.len());
        for slot_arc in &slot_arcs {
            let guard = slot_arc.lock().expect("slot lock poisoned");
            let endpoint = guard.endpoint.as_ref().map(|ep| {
                let state = match &ep.state {
                    UnixConnState::Unconnected => UnixConnStateSnapshot::Unconnected,
                    UnixConnState::Listening {
                        backlog,
                        accept_queue,
                    } => UnixConnStateSnapshot::Listening {
                        backlog: *backlog,
                        accept_queue: accept_queue.iter().copied().collect(),
                    },
                    UnixConnState::Connected { peer } => {
                        UnixConnStateSnapshot::Connected { peer: *peer }
                    }
                };
                let recv_queue = ep
                    .recv_queue
                    .iter()
                    .map(|m| UnixMessageSnapshot {
                        data: m.data.clone(),
                        offset: m.offset,
                        rights: m.rights.clone(),
                        creds: m.creds,
                        sender_addr: m.sender_addr.clone(),
                    })
                    .collect();
                UnixEndpointSnapshot {
                    sock_type: ep.sock_type,
                    state,
                    local_addr: ep.local_addr.clone(),
                    creator_creds: ep.creator_creds,
                    listen_creds: ep.listen_creds,
                    peer_creds: ep.peer_creds,
                    refs: ep.refs,
                    shut_rd: ep.shut_rd,
                    shut_wr: ep.shut_wr,
                    peer_shut_wr: ep.peer_shut_wr,
                    peer_closed: ep.peer_closed,
                    peer_reset: ep.peer_reset,
                    recv_queue,
                    options: ep.options,
                }
            });
            slots.push(UnixSlotSnapshot {
                generation: guard.generation,
                retired: guard.retired,
                endpoint,
            });
        }

        let abstract_bindings = self
            .abstract_ns
            .lock()
            .expect("abstract_ns poisoned")
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        let path_bindings = self
            .path_ns
            .lock()
            .expect("path_ns poisoned")
            .iter()
            .map(|(k, &(v, _))| (k.clone(), v))
            .collect();

        UnixTableSnapshot {
            sandbox_epoch: self.sandbox_epoch,
            slots,
            abstract_bindings,
            path_bindings,
        }
    }

    /// Restore a [`UnixTable`] in Resume mode (exact epoch, handles, peers, queues, bindings).
    pub fn restore_resume(snap: &UnixTableSnapshot) -> Self {
        Self::restore_with_epoch(snap, snap.sandbox_epoch)
    }

    /// Restore a [`UnixTable`] in Clone mode.
    ///
    /// Connected Unix socket pairs, queued data, ancillary descriptors, and abstract
    /// bindings all survive Clone; only `sandbox_epoch` advances to `new_epoch`.
    pub fn restore_clone(snap: &UnixTableSnapshot, new_epoch: SandboxEpoch) -> Self {
        Self::restore_with_epoch(snap, new_epoch)
    }

    fn restore_with_epoch(snap: &UnixTableSnapshot, epoch: SandboxEpoch) -> Self {
        let mut slots = Vec::with_capacity(snap.slots.len());
        let mut free_list = Vec::new();

        for (idx, s) in snap.slots.iter().enumerate() {
            let endpoint = s.endpoint.as_ref().map(|ep| {
                let state = match &ep.state {
                    UnixConnStateSnapshot::Unconnected => UnixConnState::Unconnected,
                    UnixConnStateSnapshot::Listening {
                        backlog,
                        accept_queue,
                    } => UnixConnState::Listening {
                        backlog: *backlog,
                        accept_queue: accept_queue.iter().copied().collect(),
                    },
                    UnixConnStateSnapshot::Connected { peer } => {
                        UnixConnState::Connected { peer: *peer }
                    }
                };
                let mut recv_bytes = 0usize;
                let mut recv_queue = VecDeque::with_capacity(ep.recv_queue.len());
                for m in &ep.recv_queue {
                    let msg = UnixMessage {
                        data: m.data.clone(),
                        offset: m.offset,
                        rights: m.rights.clone(),
                        creds: m.creds,
                        sender_addr: m.sender_addr.clone(),
                    };
                    recv_bytes += msg.unread_len();
                    recv_queue.push_back(msg);
                }
                UnixEndpoint {
                    sock_type: ep.sock_type,
                    state,
                    local_addr: ep.local_addr.clone(),
                    creator_creds: ep.creator_creds,
                    listen_creds: ep.listen_creds,
                    peer_creds: ep.peer_creds,
                    refs: ep.refs,
                    shut_rd: ep.shut_rd,
                    shut_wr: ep.shut_wr,
                    peer_shut_wr: ep.peer_shut_wr,
                    peer_closed: ep.peer_closed,
                    peer_reset: ep.peer_reset,
                    recv_queue,
                    recv_bytes,
                    options: ep.options,
                    recycled_buf: None,
                }
            });

            if endpoint.is_none() && !s.retired {
                free_list.push(idx as u32);
            }

            slots.push(Arc::new(Mutex::new(Slot {
                generation: s.generation,
                retired: s.retired,
                endpoint,
            })));
        }

        let abstract_ns: BTreeMap<Vec<u8>, EndpointId> =
            snap.abstract_bindings.iter().cloned().collect();
        let path_ns: BTreeMap<Vec<u8>, crate::unix::PathBinding> = snap
            .path_bindings
            .iter()
            .map(|(k, id)| (k.clone(), (*id, None)))
            .collect();

        Self {
            sandbox_epoch: epoch,
            gc_lock: RwLock::new(()),
            slots: RwLock::new(slots),
            free_list: Mutex::new(free_list),
            abstract_ns: Mutex::new(abstract_ns),
            path_ns: Mutex::new(path_ns),
            path_hook: None,
            autobind_next: core::sync::atomic::AtomicU32::new(1),
        }
    }
}

impl UnixTableSnapshot {
    /// Deterministically serialize this snapshot to little-endian bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(&UNIX_SNAP_MAGIC);
        out.extend_from_slice(&UNIX_SNAP_VERSION.to_le_bytes());
        out.extend_from_slice(&self.sandbox_epoch.raw().to_le_bytes());

        out.extend_from_slice(&(self.slots.len() as u32).to_le_bytes());
        for s in &self.slots {
            out.extend_from_slice(&s.generation.to_le_bytes());
            out.push(u8::from(s.retired));
            match &s.endpoint {
                None => out.push(0),
                Some(ep) => {
                    out.push(1);
                    encode_endpoint(&mut out, ep);
                }
            }
        }

        encode_bindings(&mut out, &self.abstract_bindings);
        encode_bindings(&mut out, &self.path_bindings);
        out
    }

    /// Deserialize a snapshot produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut cur = Cursor::new(bytes);
        let magic = cur.read_array::<4>()?;
        if magic != UNIX_SNAP_MAGIC {
            return Err(SnapshotError::BadMagic);
        }
        let version = cur.read_u32()?;
        if version != UNIX_SNAP_VERSION {
            return Err(SnapshotError::UnsupportedVersion(version));
        }

        let sandbox_epoch = SandboxEpoch(cur.read_u64()?);
        let slot_count = cur.read_u32()? as usize;
        let mut slots = Vec::with_capacity(slot_count.min(65536));
        for _ in 0..slot_count {
            let generation = cur.read_u32()?;
            let retired = cur.read_bool()?;
            let endpoint = match cur.read_u8()? {
                0 => None,
                1 => Some(decode_endpoint(&mut cur)?),
                _ => return Err(SnapshotError::InvalidData("bad endpoint present tag")),
            };
            slots.push(UnixSlotSnapshot {
                generation,
                retired,
                endpoint,
            });
        }

        let abstract_bindings = decode_bindings(&mut cur)?;
        let path_bindings = decode_bindings(&mut cur)?;
        Ok(Self {
            sandbox_epoch,
            slots,
            abstract_bindings,
            path_bindings,
        })
    }
}

fn encode_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_addr(out: &mut Vec<u8>, addr: &UnixAddr) {
    match addr {
        UnixAddr::Unbound => out.push(0),
        UnixAddr::Abstract(name) => {
            out.push(1);
            encode_bytes(out, name);
        }
        UnixAddr::Pathname(path) => {
            out.push(2);
            encode_bytes(out, path);
        }
    }
}

fn encode_opt_creds(out: &mut Vec<u8>, creds: Option<PeerCredentials>) {
    match creds {
        None => out.push(0),
        Some(c) => {
            out.push(1);
            out.extend_from_slice(&c.to_le_bytes());
        }
    }
}

fn encode_options(out: &mut Vec<u8>, o: &SocketOptions) {
    out.push(u8::from(o.reuse_addr));
    out.push(u8::from(o.reuse_port));
    out.push(u8::from(o.broadcast));
    out.push(u8::from(o.keepalive));
    out.push(u8::from(o.passcred));
    out.extend_from_slice(&o.sndbuf.to_le_bytes());
    out.extend_from_slice(&o.rcvbuf.to_le_bytes());
    out.push(u8::from(o.linger.onoff));
    out.extend_from_slice(&o.linger.linger_secs.to_le_bytes());
    out.extend_from_slice(&o.rcvtimeo.tv_sec.to_le_bytes());
    out.extend_from_slice(&o.rcvtimeo.tv_usec.to_le_bytes());
    out.extend_from_slice(&o.sndtimeo.tv_sec.to_le_bytes());
    out.extend_from_slice(&o.sndtimeo.tv_usec.to_le_bytes());
    out.extend_from_slice(&o.last_error.to_le_bytes());
    out.push(u8::from(o.tcp_nodelay));
    out.push(u8::from(o.tcp_cork));
    out.extend_from_slice(&o.tcp_keepidle.to_le_bytes());
    out.extend_from_slice(&o.tcp_keepintvl.to_le_bytes());
    out.extend_from_slice(&o.tcp_keepcnt.to_le_bytes());
    out.extend_from_slice(&o.tcp_maxseg.to_le_bytes());
    out.extend_from_slice(&o.tcp_user_timeout.to_le_bytes());
    out.extend_from_slice(&o.ip_ttl.to_le_bytes());
    out.push(u8::from(o.ipv6_v6only));
    out.extend_from_slice(&o.ipv6_unicast_hops.to_le_bytes());
}

fn encode_endpoint(out: &mut Vec<u8>, ep: &UnixEndpointSnapshot) {
    out.extend_from_slice(&ep.sock_type.to_raw().to_le_bytes());
    match &ep.state {
        UnixConnStateSnapshot::Unconnected => out.push(0),
        UnixConnStateSnapshot::Listening {
            backlog,
            accept_queue,
        } => {
            out.push(1);
            out.extend_from_slice(&(*backlog as u32).to_le_bytes());
            out.extend_from_slice(&(accept_queue.len() as u32).to_le_bytes());
            for id in accept_queue {
                out.extend_from_slice(&id.to_le_bytes());
            }
        }
        UnixConnStateSnapshot::Connected { peer } => {
            out.push(2);
            out.extend_from_slice(&peer.to_le_bytes());
        }
    }
    encode_addr(out, &ep.local_addr);
    out.extend_from_slice(&ep.creator_creds.to_le_bytes());
    encode_opt_creds(out, ep.listen_creds);
    encode_opt_creds(out, ep.peer_creds);
    out.extend_from_slice(&ep.refs.fd_refs.to_le_bytes());
    out.extend_from_slice(&ep.refs.inflight_refs.to_le_bytes());
    out.extend_from_slice(&ep.refs.blocker_pins.to_le_bytes());
    out.push(u8::from(ep.shut_rd));
    out.push(u8::from(ep.shut_wr));
    out.push(u8::from(ep.peer_shut_wr));
    out.push(u8::from(ep.peer_closed));
    out.push(u8::from(ep.peer_reset));
    encode_options(out, &ep.options);

    out.extend_from_slice(&(ep.recv_queue.len() as u32).to_le_bytes());
    for msg in &ep.recv_queue {
        encode_bytes(out, &msg.data);
        out.extend_from_slice(&(msg.offset as u32).to_le_bytes());
        out.extend_from_slice(&(msg.rights.len() as u32).to_le_bytes());
        for fd in &msg.rights {
            out.extend_from_slice(&fd.index.to_le_bytes());
            out.extend_from_slice(&fd.generation.to_le_bytes());
            match fd.unix_endpoint {
                None => out.push(0),
                Some(id) => {
                    out.push(1);
                    out.extend_from_slice(&id.to_le_bytes());
                }
            }
        }
        encode_opt_creds(out, msg.creds);
        encode_addr(out, &msg.sender_addr);
    }
}

fn encode_bindings(out: &mut Vec<u8>, bindings: &[(Vec<u8>, EndpointId)]) {
    out.extend_from_slice(&(bindings.len() as u32).to_le_bytes());
    for (name, id) in bindings {
        encode_bytes(out, name);
        out.extend_from_slice(&id.to_le_bytes());
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_slice(&mut self, n: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(SnapshotError::UnexpectedEof)?;
        if end > self.buf.len() {
            return Err(SnapshotError::UnexpectedEof);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], SnapshotError> {
        let s = self.read_slice(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(s);
        Ok(arr)
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_bool(&mut self) -> Result<bool, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(SnapshotError::InvalidData("bad bool byte")),
        }
    }

    fn read_i32(&mut self) -> Result<i32, SnapshotError> {
        Ok(i32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_i64(&mut self) -> Result<i64, SnapshotError> {
        Ok(i64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_vec(&mut self) -> Result<Vec<u8>, SnapshotError> {
        let len = self.read_u32()? as usize;
        Ok(self.read_slice(len)?.to_vec())
    }

    fn read_endpoint_id(&mut self) -> Result<EndpointId, SnapshotError> {
        Ok(EndpointId::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_creds(&mut self) -> Result<PeerCredentials, SnapshotError> {
        let b = self.read_array::<12>()?;
        PeerCredentials::from_le_bytes(&b).map_err(|_| SnapshotError::InvalidData("bad ucred"))
    }

    fn read_opt_creds(&mut self) -> Result<Option<PeerCredentials>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_creds()?)),
            _ => Err(SnapshotError::InvalidData("bad opt creds tag")),
        }
    }

    fn read_addr(&mut self) -> Result<UnixAddr, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(UnixAddr::Unbound),
            1 => Ok(UnixAddr::Abstract(self.read_vec()?)),
            2 => Ok(UnixAddr::Pathname(self.read_vec()?)),
            _ => Err(SnapshotError::InvalidData("bad UnixAddr tag")),
        }
    }
}

fn decode_options(cur: &mut Cursor<'_>) -> Result<SocketOptions, SnapshotError> {
    Ok(SocketOptions {
        reuse_addr: cur.read_bool()?,
        reuse_port: cur.read_bool()?,
        broadcast: cur.read_bool()?,
        keepalive: cur.read_bool()?,
        passcred: cur.read_bool()?,
        has_bpf_filter: false,
        no_check: false,
        timestamp: false,
        sndbuf: cur.read_u32()?,
        rcvbuf: cur.read_u32()?,
        sndbuf_locked: false,
        rcvbuf_locked: false,
        linger: Linger {
            onoff: cur.read_bool()?,
            linger_secs: cur.read_i32()?,
        },
        rcvtimeo: SocketTimeout {
            tv_sec: cur.read_i64()?,
            tv_usec: cur.read_i64()?,
        },
        sndtimeo: SocketTimeout {
            tv_sec: cur.read_i64()?,
            tv_usec: cur.read_i64()?,
        },
        last_error: cur.read_i32()?,
        tcp_nodelay: cur.read_bool()?,
        tcp_cork: cur.read_bool()?,
        tcp_keepidle: cur.read_i32()?,
        tcp_keepintvl: cur.read_i32()?,
        tcp_keepcnt: cur.read_i32()?,
        tcp_maxseg: cur.read_i32()?,
        tcp_user_timeout: cur.read_u32()?,
        ip_ttl: cur.read_i32()?,
        ipv6_v6only: cur.read_bool()?,
        ipv6_unicast_hops: cur.read_i32()?,
        ..SocketOptions::default()
    })
}

fn decode_endpoint(cur: &mut Cursor<'_>) -> Result<UnixEndpointSnapshot, SnapshotError> {
    let sock_type = UnixSockType::from_raw(cur.read_i32()?)
        .map_err(|_| SnapshotError::InvalidData("bad UnixSockType"))?;
    let state = match cur.read_u8()? {
        0 => UnixConnStateSnapshot::Unconnected,
        1 => {
            let backlog = cur.read_u32()? as usize;
            let qlen = cur.read_u32()? as usize;
            let mut accept_queue = Vec::with_capacity(qlen.min(4096));
            for _ in 0..qlen {
                accept_queue.push(cur.read_endpoint_id()?);
            }
            UnixConnStateSnapshot::Listening {
                backlog,
                accept_queue,
            }
        }
        2 => UnixConnStateSnapshot::Connected {
            peer: cur.read_endpoint_id()?,
        },
        _ => return Err(SnapshotError::InvalidData("bad UnixConnState tag")),
    };
    let local_addr = cur.read_addr()?;
    let creator_creds = cur.read_creds()?;
    let listen_creds = cur.read_opt_creds()?;
    let peer_creds = cur.read_opt_creds()?;
    let refs = UnixRefCounts {
        fd_refs: cur.read_u32()?,
        inflight_refs: cur.read_u32()?,
        blocker_pins: cur.read_u32()?,
    };
    let shut_rd = cur.read_bool()?;
    let shut_wr = cur.read_bool()?;
    let peer_shut_wr = cur.read_bool()?;
    let peer_closed = cur.read_bool()?;
    let peer_reset = cur.read_bool()?;
    let options = decode_options(cur)?;

    let msg_count = cur.read_u32()? as usize;
    let mut recv_queue = Vec::with_capacity(msg_count.min(4096));
    for _ in 0..msg_count {
        let data = cur.read_vec()?;
        let offset = cur.read_u32()? as usize;
        if offset > data.len() {
            return Err(SnapshotError::InvalidData("message offset exceeds length"));
        }
        let rights_count = cur.read_u32()? as usize;
        let mut rights = Vec::with_capacity(rights_count.min(crate::abi::SCM_MAX_FD));
        for _ in 0..rights_count {
            let index = cur.read_u32()?;
            let generation = cur.read_u32()?;
            let unix_endpoint = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_endpoint_id()?),
                _ => return Err(SnapshotError::InvalidData("bad FdHandle tag")),
            };
            rights.push(FdHandle {
                index,
                generation,
                unix_endpoint,
            });
        }
        let creds = cur.read_opt_creds()?;
        let sender_addr = cur.read_addr()?;
        recv_queue.push(UnixMessageSnapshot {
            data,
            offset,
            rights,
            creds,
            sender_addr,
        });
    }

    Ok(UnixEndpointSnapshot {
        sock_type,
        state,
        local_addr,
        creator_creds,
        listen_creds,
        peer_creds,
        refs,
        shut_rd,
        shut_wr,
        peer_shut_wr,
        peer_closed,
        peer_reset,
        recv_queue,
        options,
    })
}

fn decode_bindings(cur: &mut Cursor<'_>) -> Result<Vec<(Vec<u8>, EndpointId)>, SnapshotError> {
    let count = cur.read_u32()? as usize;
    let mut out = Vec::with_capacity(count.min(65536));
    for _ in 0..count {
        let name = cur.read_vec()?;
        let id = cur.read_endpoint_id()?;
        out.push((name, id));
    }
    Ok(out)
}

fn encode_unix_sol_options(out: &mut Vec<u8>, o: &SocketOptions) {
    let mut flags = 0u16;
    if o.reuse_addr {
        flags |= UNIX_OPT_REUSE_ADDR;
    }
    if o.reuse_port {
        flags |= UNIX_OPT_REUSE_PORT;
    }
    if o.broadcast {
        flags |= UNIX_OPT_BROADCAST;
    }
    if o.keepalive {
        flags |= UNIX_OPT_KEEPALIVE;
    }
    if o.passcred {
        flags |= UNIX_OPT_PASSCRED;
    }
    if o.has_bpf_filter {
        flags |= UNIX_OPT_BPF_FILTER;
    }
    if o.no_check {
        flags |= UNIX_OPT_NO_CHECK;
    }
    if o.timestamp {
        flags |= UNIX_OPT_TIMESTAMP;
    }
    if o.sndbuf_locked {
        flags |= UNIX_OPT_SNDBUF_LOCKED;
    }
    if o.rcvbuf_locked {
        flags |= UNIX_OPT_RCVBUF_LOCKED;
    }
    if o.linger.onoff {
        flags |= UNIX_OPT_LINGER_ONOFF;
    }
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&o.sndbuf.to_le_bytes());
    out.extend_from_slice(&o.rcvbuf.to_le_bytes());
    out.extend_from_slice(&o.linger.linger_secs.to_le_bytes());
    out.extend_from_slice(&o.rcvtimeo.tv_sec.to_le_bytes());
    out.extend_from_slice(&o.rcvtimeo.tv_usec.to_le_bytes());
    out.extend_from_slice(&o.sndtimeo.tv_sec.to_le_bytes());
    out.extend_from_slice(&o.sndtimeo.tv_usec.to_le_bytes());
    out.extend_from_slice(&o.rcvlowat.to_le_bytes());
    out.extend_from_slice(&o.last_error.to_le_bytes());
}

struct ListeningAbstractRecord {
    sock_type: UnixSockType,
    backlog: usize,
    name: Vec<u8>,
    creator_creds: PeerCredentials,
    listen_creds: Option<PeerCredentials>,
    options: SocketOptions,
}

fn decode_unix_sol_options(cur: &mut Cursor<'_>) -> Result<SocketOptions, SnapshotError> {
    let flags = cur.read_u16()?;
    if (flags & !UNIX_OPT_VALID_MASK) != 0 {
        return Err(SnapshotError::InvalidData(
            "unknown Unix socket option flag bits",
        ));
    }
    let sndbuf = cur.read_u32()?;
    let rcvbuf = cur.read_u32()?;
    if !(MIN_SO_SNDBUF..=MAX_SO_BUF).contains(&sndbuf) {
        return Err(SnapshotError::InvalidData("invalid Unix socket SO_SNDBUF"));
    }
    if !(MIN_SO_RCVBUF..=MAX_SO_BUF).contains(&rcvbuf) {
        return Err(SnapshotError::InvalidData("invalid Unix socket SO_RCVBUF"));
    }
    let linger_secs = cur.read_i32()?;
    let rcv_sec = cur.read_i64()?;
    let rcv_usec = cur.read_i64()?;
    if rcv_sec < 0 || !(0..1_000_000).contains(&rcv_usec) {
        return Err(SnapshotError::InvalidData(
            "invalid Unix socket SO_RCVTIMEO",
        ));
    }
    let snd_sec = cur.read_i64()?;
    let snd_usec = cur.read_i64()?;
    if snd_sec < 0 || !(0..1_000_000).contains(&snd_usec) {
        return Err(SnapshotError::InvalidData(
            "invalid Unix socket SO_SNDTIMEO",
        ));
    }
    let rcvlowat = cur.read_i32()?;
    if rcvlowat < 1 {
        return Err(SnapshotError::InvalidData(
            "invalid Unix socket SO_RCVLOWAT",
        ));
    }
    let last_error = cur.read_i32()?;
    if last_error < 0 {
        return Err(SnapshotError::InvalidData("invalid Unix socket SO_ERROR"));
    }
    Ok(SocketOptions {
        reuse_addr: (flags & UNIX_OPT_REUSE_ADDR) != 0,
        reuse_port: (flags & UNIX_OPT_REUSE_PORT) != 0,
        broadcast: (flags & UNIX_OPT_BROADCAST) != 0,
        keepalive: (flags & UNIX_OPT_KEEPALIVE) != 0,
        passcred: (flags & UNIX_OPT_PASSCRED) != 0,
        has_bpf_filter: (flags & UNIX_OPT_BPF_FILTER) != 0,
        no_check: (flags & UNIX_OPT_NO_CHECK) != 0,
        timestamp: (flags & UNIX_OPT_TIMESTAMP) != 0,
        sndbuf,
        rcvbuf,
        sndbuf_locked: (flags & UNIX_OPT_SNDBUF_LOCKED) != 0,
        rcvbuf_locked: (flags & UNIX_OPT_RCVBUF_LOCKED) != 0,
        linger: Linger {
            onoff: (flags & UNIX_OPT_LINGER_ONOFF) != 0,
            linger_secs,
        },
        rcvtimeo: SocketTimeout {
            tv_sec: rcv_sec,
            tv_usec: rcv_usec,
        },
        sndtimeo: SocketTimeout {
            tv_sec: snd_sec,
            tv_usec: snd_usec,
        },
        rcvlowat,
        last_error,
        ..SocketOptions::default()
    })
}

fn decode_listening_abstract_record(
    bytes: &[u8],
) -> Result<ListeningAbstractRecord, SnapshotError> {
    let mut cur = Cursor::new(bytes);
    if cur.read_array::<4>()? != LISTENING_ABSTRACT_MAGIC {
        return Err(SnapshotError::BadMagic);
    }
    let sock_type = match cur.read_u8()? {
        1 => UnixSockType::Stream,
        2 => UnixSockType::SeqPacket,
        _ => {
            return Err(SnapshotError::InvalidData(
                "invalid listening Unix socket type",
            ));
        }
    };
    let backlog = cur.read_u32()? as usize;
    if !(1..=UNIX_MAX_BACKLOG).contains(&backlog) {
        return Err(SnapshotError::InvalidData(
            "invalid listening Unix socket backlog",
        ));
    }
    let name_len = cur.read_u32()? as usize;
    if name_len == 0 || name_len > UNIX_PATH_MAX - 1 {
        return Err(SnapshotError::InvalidData(
            "invalid listening Unix socket abstract name length",
        ));
    }
    let name = cur.read_slice(name_len)?.to_vec();
    let creator_creds = cur.read_creds()?;
    let listen_creds = cur.read_opt_creds()?;
    let options = match cur.read_u8()? {
        0 => SocketOptions::default(),
        1 => decode_unix_sol_options(&mut cur)?,
        _ => {
            return Err(SnapshotError::InvalidData(
                "invalid listening Unix socket options tag",
            ));
        }
    };
    if cur.pos != bytes.len() {
        return Err(SnapshotError::InvalidData(
            "trailing bytes in listening Unix socket record",
        ));
    }
    Ok(ListeningAbstractRecord {
        sock_type,
        backlog,
        name,
        creator_creds,
        listen_creds,
        options,
    })
}

impl UnixTable {
    pub fn capture_listening_abstract_snapshot(&self, id: EndpointId) -> Result<Vec<u8>, String> {
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let arc = self
            .slot_arc(id.index)
            .map_err(|_| "stale or closed Unix socket".to_owned())?;
        let guard = arc.lock().expect("slot lock poisoned");
        let ep = guard
            .live_ref(id)
            .map_err(|_| "stale or closed Unix socket".to_owned())?;

        let sock_type_tag = match ep.sock_type {
            UnixSockType::Stream => 1u8,
            UnixSockType::SeqPacket => 2u8,
            UnixSockType::Dgram => return Err("datagram Unix socket is not supported".to_owned()),
        };
        if matches!(ep.state, UnixConnState::Connected { .. }) {
            return Err("connected Unix socket is not supported".to_owned());
        }
        let name = match &ep.local_addr {
            UnixAddr::Unbound => return Err("unbound Unix socket is not supported".to_owned()),
            UnixAddr::Pathname(_) => {
                return Err("path-bound Unix socket is not supported".to_owned());
            }
            UnixAddr::Abstract(name) => name,
        };
        if name.is_empty() || name.len() > UNIX_PATH_MAX - 1 {
            return Err("invalid abstract Unix socket name".to_owned());
        }
        let backlog = match &ep.state {
            UnixConnState::Listening {
                backlog,
                accept_queue,
            } => {
                if !accept_queue.is_empty() {
                    return Err("listening Unix socket has pending connections".to_owned());
                }
                u32::try_from(*backlog)
                    .ok()
                    .filter(|&b| (1..=UNIX_MAX_BACKLOG as u32).contains(&b))
                    .ok_or_else(|| "invalid listening Unix socket backlog".to_owned())?
            }
            UnixConnState::Unconnected => {
                return Err("non-listening Unix socket is not supported".to_owned());
            }
            UnixConnState::Connected { .. } => unreachable!(),
        };
        if !ep.recv_queue.is_empty() || ep.recv_bytes != 0 {
            return Err("Unix socket has queued data or passed descriptors".to_owned());
        }
        if ep.refs.inflight_refs != 0 {
            return Err("Unix socket is in flight via SCM_RIGHTS".to_owned());
        }
        if ep.refs.blocker_pins != 0 {
            return Err("Unix socket has active blocker pins".to_owned());
        }
        if ep.peer_creds.is_some() || ep.peer_shut_wr || ep.peer_closed || ep.peer_reset {
            return Err("Unix socket has peer state".to_owned());
        }
        if ep.shut_rd || ep.shut_wr {
            return Err("shutdown Unix socket is not supported".to_owned());
        }

        let mut out = Vec::with_capacity(64 + name.len());
        out.extend_from_slice(&LISTENING_ABSTRACT_MAGIC);
        out.push(sock_type_tag);
        out.extend_from_slice(&backlog.to_le_bytes());
        encode_bytes(&mut out, name);
        out.extend_from_slice(&ep.creator_creds.to_le_bytes());
        encode_opt_creds(&mut out, ep.listen_creds);
        if ep.options == SocketOptions::default() {
            out.push(0);
        } else {
            out.push(1);
            encode_unix_sol_options(&mut out, &ep.options);
        }
        Ok(out)
    }

    pub fn restore_listening_abstract_snapshot(
        &self,
        bytes: &[u8],
    ) -> Result<(EndpointId, UnixSockType), String> {
        let rec = decode_listening_abstract_record(bytes).map_err(|e| e.to_string())?;

        // Lock order: gc_lock -> abstract_ns -> Slot[idx].
        let _gc = self.gc_lock.read().expect("gc_lock poisoned");
        let (idx, arc) = self
            .alloc_slot_index()
            .map_err(|e| format!("failed to allocate Unix socket slot: {e:?}"))?;
        let mut ns = self.abstract_ns.lock().expect("abstract_ns poisoned");
        if ns.contains_key(&rec.name) {
            drop(ns);
            self.return_unused_slot_index(idx);
            return Err("duplicate abstract Unix socket name in snapshot".to_owned());
        }
        let mut guard = arc.lock().expect("slot lock poisoned");
        let generation = guard.advance_generation_to_live();
        let id = EndpointId::new(idx, generation);
        let mut ep = UnixEndpoint::new(rec.sock_type, rec.creator_creds, 1);
        ep.state = UnixConnState::Listening {
            backlog: rec.backlog,
            accept_queue: VecDeque::new(),
        };
        ep.local_addr = UnixAddr::Abstract(rec.name.clone());
        ep.listen_creds = rec.listen_creds;
        ep.options = rec.options;
        guard.endpoint = Some(ep);
        ns.insert(rec.name, id);
        Ok((id, rec.sock_type))
    }
}
