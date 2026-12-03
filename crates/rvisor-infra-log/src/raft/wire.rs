//! Compact little-endian binary wire framing (`b"RVRF"`, v3) for replicated Raft RPCs.
//!
//! Zero external dependencies. Enforces [`MAX_RAFT_FRAME_PAYLOAD`] (32 MiB) on
//! both encode and decode and uses stream-safe bounded reads (`min(64 KiB)`
//! initial capacity + `Read::take`) so corrupt or malicious headers cannot
//! trigger upfront OOM allocations.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use rvisor_protocol::{LeaderTerm, WireError};

/// Globally unique identifier for a Raft peer within a consensus group (`>= 1`).
///
/// `0` is reserved as a sentinel for "no node / no vote".
pub type NodeId = u64;

/// 4-byte binary frame magic identifying Raft peer-to-peer frames (`"RVRF"`).
pub const RAFT_FRAME_MAGIC: [u8; 4] = *b"RVRF";

/// Current Raft wire protocol version. A frame at any other version is refused, so replicas whose
/// builds disagree on the layout of the commands inside entries exchange nothing.
pub const RAFT_WIRE_VERSION: u16 = 3;

/// Maximum permitted Raft frame payload length (32 MiB).
pub const MAX_RAFT_FRAME_PAYLOAD: u32 = 32 * 1024 * 1024;

/// Maximum permitted byte length for a single proposed log entry payload (16 MiB).
///
/// Leaves ample headroom below [`MAX_RAFT_FRAME_PAYLOAD`] for RPC headers and framing.
pub const MAX_PROPOSAL_BYTES: usize = (MAX_RAFT_FRAME_PAYLOAD as usize) / 2;

/// Soft payload byte budget for batching entries into a single `AppendEntries` RPC (4 MiB).
///
/// Always allows at least one entry (up to [`MAX_PROPOSAL_BYTES`]) so a large
/// single entry still replicates cleanly without exceeding [`MAX_RAFT_FRAME_PAYLOAD`].
pub const MAX_APPEND_ENTRIES_BYTES: usize = 4 * 1024 * 1024;

/// Maximum permitted payload length for a single `InstallSnapshot` chunk frame (31.75 MiB).
///
/// Reserves 256 KiB below [`MAX_RAFT_FRAME_PAYLOAD`] for the `InstallSnapshot`
/// RPC header and serialized [`ClusterConfig`]. Multi-chunk snapshots up to
/// [`MAX_TOTAL_SNAPSHOT_BYTES`] are streamed across multiple frames using
/// [`DEFAULT_SNAPSHOT_CHUNK_BYTES`] chunks.
pub const MAX_SNAPSHOT_BYTES: usize = (MAX_RAFT_FRAME_PAYLOAD as usize) - 256 * 1024;

/// Default payload byte size for each chunk of a streamed `InstallSnapshot` RPC (4 MiB).
///
/// Keeps each frame well below [`MAX_RAFT_FRAME_PAYLOAD`] so heartbeats and
/// replication traffic interleave cleanly between snapshot chunks.
pub const DEFAULT_SNAPSHOT_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Maximum permitted total byte length for a reassembled state-machine snapshot (~4 GiB).
///
/// Bounded by `u32::MAX` to match the `data_len` field of the v2 `raft.snap` on-disk format.
pub const MAX_TOTAL_SNAPSHOT_BYTES: usize = u32::MAX as usize;

/// Fixed 12-byte Raft frame header length:
/// `magic[4] + version[2] + msg_type[2] + payload_len[4]`.
pub const RAFT_FRAME_HEADER_LEN: usize = 12;

/// Cap for upfront read buffer allocation when streaming frames off a socket.
const INITIAL_READ_CAP: usize = 64 * 1024;

/// Cap for upfront `Vec::with_capacity` on untrusted repeated wire counts.
const MAX_INITIAL_VEC_CAP: usize = 4096;

/// Errors produced when encoding, decoding, or streaming Raft wire frames.
#[derive(Debug)]
pub enum RaftWireError {
    Io(io::Error),
    Wire(WireError),
    FrameTooLarge { len: u32, max: u32 },
}

impl fmt::Display for RaftWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "raft wire io error: {e}"),
            Self::Wire(e) => write!(f, "raft wire decode error: {e}"),
            Self::FrameTooLarge { len, max } => {
                write!(f, "raft frame payload too large: {len} > {max}")
            }
        }
    }
}

impl std::error::Error for RaftWireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Wire(e) => Some(e),
            Self::FrameTooLarge { .. } => None,
        }
    }
}

impl From<io::Error> for RaftWireError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WireError> for RaftWireError {
    fn from(err: WireError) -> Self {
        match err {
            WireError::FrameTooLarge { len, max } => Self::FrameTooLarge { len, max },
            other => Self::Wire(other),
        }
    }
}

/// Discriminant for entries stored in a replicated Raft log.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum EntryKind {
    /// Application state-machine command payload.
    Normal = 0,
    /// Leader commit barrier appended immediately upon election (Raft §5.4.2 / §8).
    Noop = 1,
    /// Dynamic membership configuration change (Raft §6).
    ConfChange = 2,
}

impl EntryKind {
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(Self::Normal),
            1 => Ok(Self::Noop),
            2 => Ok(Self::ConfChange),
            other => Err(WireError::InvalidDiscriminant {
                field: "raft.entry_kind",
                value: u64::from(other),
            }),
        }
    }
}

/// Single entry in a replicated Raft log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogEntry {
    pub index: u64,
    pub term: LeaderTerm,
    pub kind: EntryKind,
    pub payload: Vec<u8>,
}

/// Serialized single-server Raft §6 membership transition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfChange {
    /// Add a non-voting learner replica at `addr`.
    AddLearner { node_id: NodeId, addr: SocketAddr },
    /// Promote an existing learner to a full voting member.
    PromoteLearner { node_id: NodeId },
    /// Remove an existing voting member from the voting set.
    RemoveVoter { node_id: NodeId },
}

/// Dynamic cluster membership configuration (voters, non-voting learners, and peer endpoints).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClusterConfig {
    pub voters: Vec<NodeId>,
    pub learners: Vec<NodeId>,
    pub addrs: Vec<(NodeId, SocketAddr)>,
}

impl ClusterConfig {
    /// Construct a validated voter-only configuration from `(node_id, addr)` pairs.
    ///
    /// # Panics
    /// Panics if `nodes` is empty, contains `node_id == 0`, or contains duplicate `node_id`s.
    /// Use [`Self::try_voters_only`] for untrusted or fallible inputs.
    pub fn voters_only(nodes: Vec<(NodeId, SocketAddr)>) -> Self {
        Self::try_voters_only(nodes).expect("invalid ClusterConfig::voters_only input")
    }

    /// Fallibly construct a validated voter-only configuration from `(node_id, addr)` pairs.
    pub fn try_voters_only(nodes: Vec<(NodeId, SocketAddr)>) -> Result<Self, WireError> {
        let mut voters = Vec::with_capacity(nodes.len());
        let mut addrs = Vec::with_capacity(nodes.len());
        for (id, addr) in nodes {
            if id == 0 {
                return Err(WireError::InvalidField("cluster_config.zero_node_id"));
            }
            if voters.contains(&id) {
                return Err(WireError::InvalidField("cluster_config.duplicate_voter"));
            }
            voters.push(id);
            addrs.push((id, addr));
        }
        let cfg = Self {
            voters,
            learners: Vec::new(),
            addrs,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate structural invariants of this membership configuration:
    /// - `voters` is non-empty
    /// - every voter, learner, and address entry has `node_id != 0`
    /// - no duplicate voter IDs, no duplicate learner IDs, and no voter/learner overlap
    pub fn validate(&self) -> Result<(), WireError> {
        if self.voters.is_empty() {
            return Err(WireError::InvalidField("cluster_config.voters_empty"));
        }
        for (i, &id) in self.voters.iter().enumerate() {
            if id == 0 {
                return Err(WireError::InvalidField("cluster_config.zero_node_id"));
            }
            if self.voters[..i].contains(&id) {
                return Err(WireError::InvalidField("cluster_config.duplicate_voter"));
            }
        }
        for (i, &id) in self.learners.iter().enumerate() {
            if id == 0 {
                return Err(WireError::InvalidField("cluster_config.zero_node_id"));
            }
            if self.learners[..i].contains(&id) {
                return Err(WireError::InvalidField("cluster_config.duplicate_learner"));
            }
            if self.voters.contains(&id) {
                return Err(WireError::InvalidField(
                    "cluster_config.voter_learner_overlap",
                ));
            }
        }
        for &(id, _) in &self.addrs {
            if id == 0 {
                return Err(WireError::InvalidField("cluster_config.zero_node_id"));
            }
        }
        Ok(())
    }

    /// Quorum size required for election and commit in the current voting set.
    #[inline]
    pub fn quorum_size(&self) -> usize {
        self.voters.len() / 2 + 1
    }

    #[inline]
    pub fn is_voter(&self, id: NodeId) -> bool {
        self.voters.contains(&id)
    }

    #[inline]
    pub fn is_learner(&self, id: NodeId) -> bool {
        self.learners.contains(&id)
    }

    /// Return all unique peer IDs (voters + learners) other than `self_id`.
    pub fn all_peers(&self, self_id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::with_capacity(self.voters.len() + self.learners.len());
        for &id in &self.voters {
            if id != self_id && !out.contains(&id) {
                out.push(id);
            }
        }
        for &id in &self.learners {
            if id != self_id && !out.contains(&id) {
                out.push(id);
            }
        }
        out
    }

    /// Look up the network endpoint for `id`, if known.
    pub fn addr_of(&self, id: NodeId) -> Option<SocketAddr> {
        self.addrs
            .iter()
            .find(|&&(nid, _)| nid == id)
            .map(|&(_, a)| a)
    }

    /// Apply a single-server [`ConfChange`] returning the resulting [`ClusterConfig`].
    pub fn apply_change(&self, change: &ConfChange) -> Result<Self, String> {
        let mut next = self.clone();
        match *change {
            ConfChange::AddLearner { node_id, addr } => {
                if node_id == 0 {
                    return Err("node_id must be >= 1".into());
                }
                if next.is_voter(node_id) || next.is_learner(node_id) {
                    return Err(format!("node {node_id} is already a member of the cluster"));
                }
                next.learners.push(node_id);
                next.addrs.retain(|&(nid, _)| nid != node_id);
                next.addrs.push((node_id, addr));
            }
            ConfChange::PromoteLearner { node_id } => {
                if !next.is_learner(node_id) {
                    return Err(format!("node {node_id} is not a learner"));
                }
                next.learners.retain(|&x| x != node_id);
                if !next.is_voter(node_id) {
                    next.voters.push(node_id);
                }
            }
            ConfChange::RemoveVoter { node_id } => {
                if !next.is_voter(node_id) {
                    return Err(format!("node {node_id} is not a voter"));
                }
                if next.voters.len() <= 1 {
                    return Err("cannot remove the last remaining voter".into());
                }
                next.voters.retain(|&x| x != node_id);
                next.addrs.retain(|&(nid, _)| nid != node_id);
            }
        }
        Ok(next)
    }

    /// Encode this configuration into compact little-endian binary bytes (supports IPv4 & IPv6).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            12 + self.voters.len() * 8 + self.learners.len() * 8 + self.addrs.len() * 15,
        );
        out.extend_from_slice(&(self.voters.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.learners.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.addrs.len() as u32).to_le_bytes());
        for &v in &self.voters {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for &l in &self.learners {
            out.extend_from_slice(&l.to_le_bytes());
        }
        for &(id, addr) in &self.addrs {
            out.extend_from_slice(&id.to_le_bytes());
            match addr.ip() {
                IpAddr::V4(v4) => {
                    out.push(4);
                    out.extend_from_slice(&v4.octets());
                }
                IpAddr::V6(v6) => {
                    out.push(6);
                    out.extend_from_slice(&v6.octets());
                }
            }
            out.extend_from_slice(&addr.port().to_le_bytes());
        }
        out
    }

    /// Decode a [`ClusterConfig`] from binary bytes, rejecting truncated or malformed inputs.
    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let mut cur = Cursor::new(bytes);
        let cfg = Self::decode_from(&mut cur)?;
        if cur.remaining() != 0 {
            return Err(WireError::TrailingBytes(cur.remaining()));
        }
        Ok(cfg)
    }

    fn decode_from(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        let nv = cur.read_u32()? as usize;
        let nl = cur.read_u32()? as usize;
        let na = cur.read_u32()? as usize;

        // Guard against untrusted count OOM: each voter/learner takes 8 bytes, each addr >= 15 bytes.
        let min_needed = nv
            .checked_mul(8)
            .and_then(|s| nl.checked_mul(8).and_then(|x| s.checked_add(x)))
            .and_then(|s| na.checked_mul(15).and_then(|x| s.checked_add(x)))
            .ok_or(WireError::InvalidField("cluster_config.counts"))?;
        if min_needed > cur.remaining() {
            return Err(WireError::BufferTooShort {
                expected: min_needed,
                actual: cur.remaining(),
            });
        }

        let mut voters = Vec::with_capacity(nv.min(MAX_INITIAL_VEC_CAP));
        for _ in 0..nv {
            voters.push(cur.read_u64()?);
        }
        let mut learners = Vec::with_capacity(nl.min(MAX_INITIAL_VEC_CAP));
        for _ in 0..nl {
            learners.push(cur.read_u64()?);
        }
        let mut addrs = Vec::with_capacity(na.min(MAX_INITIAL_VEC_CAP));
        for _ in 0..na {
            let id = cur.read_u64()?;
            let family = cur.read_u8()?;
            let ip = match family {
                4 => {
                    let b = cur.read_array::<4>()?;
                    IpAddr::V4(Ipv4Addr::from(b))
                }
                6 => {
                    let b = cur.read_array::<16>()?;
                    IpAddr::V6(Ipv6Addr::from(b))
                }
                other => {
                    return Err(WireError::InvalidDiscriminant {
                        field: "cluster_config.ip_family",
                        value: u64::from(other),
                    });
                }
            };
            let port = cur.read_u16()?;
            addrs.push((id, SocketAddr::new(ip, port)));
        }
        let cfg = Self {
            voters,
            learners,
            addrs,
        };
        cfg.validate()?;
        Ok(cfg)
    }
}

/// Fixed 12-byte Raft frame header.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct RaftFrameHeader {
    pub version: u16,
    pub msg_type: u16,
    pub payload_len: u32,
}

impl RaftFrameHeader {
    pub fn encode(&self) -> [u8; RAFT_FRAME_HEADER_LEN] {
        let mut out = [0u8; RAFT_FRAME_HEADER_LEN];
        out[0..4].copy_from_slice(&RAFT_FRAME_MAGIC);
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        if bytes.len() < RAFT_FRAME_HEADER_LEN {
            return Err(WireError::BufferTooShort {
                expected: RAFT_FRAME_HEADER_LEN,
                actual: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4].try_into().unwrap();
        if magic != RAFT_FRAME_MAGIC {
            return Err(WireError::InvalidMagic(magic));
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        if version != RAFT_WIRE_VERSION {
            return Err(WireError::UnsupportedVersion(version));
        }
        let msg_type = u16::from_le_bytes(bytes[6..8].try_into().unwrap());
        let payload_len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        Ok(Self {
            version,
            msg_type,
            payload_len,
        })
    }
}

/// Peer-to-peer Raft RPC messages.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RaftRpc {
    PreVote {
        next_term: LeaderTerm,
        candidate_id: NodeId,
        last_log_index: u64,
        last_log_term: LeaderTerm,
    },
    PreVoteResp {
        term: LeaderTerm,
        from: NodeId,
        vote_granted: bool,
    },
    RequestVote {
        term: LeaderTerm,
        candidate_id: NodeId,
        last_log_index: u64,
        last_log_term: LeaderTerm,
        /// `true` when triggered by `TimeoutNow` (Raft §3.10 leadership transfer): voters
        /// bypass the CheckQuorum leader-lease guard. Encoded with `MSG_FORCE_REQUEST_VOTE`
        /// so normal elections (`force == false`) stay byte-identical on the wire.
        force: bool,
    },
    RequestVoteResp {
        term: LeaderTerm,
        from: NodeId,
        vote_granted: bool,
    },
    /// Raft §3.10 leadership transfer trigger sent by the old leader once the target is
    /// caught up and the old leader has ended its lease.
    TimeoutNow { term: LeaderTerm, from: NodeId },
    AppendEntries {
        term: LeaderTerm,
        leader_id: NodeId,
        prev_log_index: u64,
        prev_log_term: LeaderTerm,
        leader_commit: u64,
        read_ctx: u64,
        entries: Vec<LogEntry>,
    },
    AppendEntriesResp {
        term: LeaderTerm,
        from: NodeId,
        success: bool,
        match_index: u64,
        conflict_term: LeaderTerm,
        conflict_index: u64,
        read_ctx: u64,
        stopped: bool,
    },
    InstallSnapshot {
        term: LeaderTerm,
        leader_id: NodeId,
        last_included_index: u64,
        last_included_term: LeaderTerm,
        config: ClusterConfig,
        /// Byte offset of `data` within the full snapshot payload (Raft §7).
        offset: u64,
        /// `true` on the final chunk of the snapshot.
        done: bool,
        data: Vec<u8>,
    },
    InstallSnapshotResp {
        term: LeaderTerm,
        from: NodeId,
        success: bool,
        match_index: u64,
        /// Next byte offset the follower expects for the in-progress chunked transfer
        /// (`0` for legacy single-chunk responses or reset-to-start).
        next_offset: u64,
    },
}

const MSG_PRE_VOTE: u16 = 1;
const MSG_PRE_VOTE_RESP: u16 = 2;
const MSG_REQUEST_VOTE: u16 = 3;
const MSG_REQUEST_VOTE_RESP: u16 = 4;
const MSG_APPEND_ENTRIES: u16 = 5;
const MSG_APPEND_ENTRIES_RESP: u16 = 6;
const MSG_INSTALL_SNAPSHOT: u16 = 7;
const MSG_INSTALL_SNAPSHOT_RESP: u16 = 8;
const MSG_TIMEOUT_NOW: u16 = 9;
const MSG_FORCE_REQUEST_VOTE: u16 = 10;
const MSG_INSTALL_SNAPSHOT_CHUNK: u16 = 11;
const MSG_INSTALL_SNAPSHOT_CHUNK_RESP: u16 = 12;

/// Minimum wire size of one encoded [`LogEntry`]: `index(8) + term(8) + kind(1) + len(4) = 21`.
const MIN_LOG_ENTRY_WIRE_LEN: usize = 21;

impl RaftRpc {
    /// Zero-copy encoder for `AppendEntries` directly from borrowed [`LogEntry`] references,
    /// avoiding cloning large batch payloads when broadcasting to multiple followers.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_append_entries_from_iter<'a, I>(
        term: LeaderTerm,
        leader_id: NodeId,
        prev_log_index: u64,
        prev_log_term: LeaderTerm,
        leader_commit: u64,
        read_ctx: u64,
        entries: I,
        count: usize,
        payload_bytes_hint: usize,
    ) -> Result<Vec<u8>, RaftWireError>
    where
        I: IntoIterator<Item = &'a LogEntry>,
    {
        let est_payload = 52usize
            .saturating_add(count.saturating_mul(MIN_LOG_ENTRY_WIRE_LEN))
            .saturating_add(payload_bytes_hint);
        if est_payload > MAX_RAFT_FRAME_PAYLOAD as usize {
            return Err(RaftWireError::FrameTooLarge {
                len: u32::try_from(est_payload).unwrap_or(u32::MAX),
                max: MAX_RAFT_FRAME_PAYLOAD,
            });
        }

        let mut out = Vec::with_capacity(RAFT_FRAME_HEADER_LEN + est_payload);
        out.resize(RAFT_FRAME_HEADER_LEN, 0);
        out.extend_from_slice(&term.0.to_le_bytes());
        out.extend_from_slice(&leader_id.to_le_bytes());
        out.extend_from_slice(&prev_log_index.to_le_bytes());
        out.extend_from_slice(&prev_log_term.0.to_le_bytes());
        out.extend_from_slice(&leader_commit.to_le_bytes());
        out.extend_from_slice(&read_ctx.to_le_bytes());
        out.extend_from_slice(&(count as u32).to_le_bytes());

        let mut written = 0usize;
        for entry in entries {
            written += 1;
            out.extend_from_slice(&entry.index.to_le_bytes());
            out.extend_from_slice(&entry.term.0.to_le_bytes());
            out.push(entry.kind as u8);
            let plen =
                u32::try_from(entry.payload.len()).map_err(|_| RaftWireError::FrameTooLarge {
                    len: u32::MAX,
                    max: MAX_RAFT_FRAME_PAYLOAD,
                })?;
            out.extend_from_slice(&plen.to_le_bytes());
            out.extend_from_slice(&entry.payload);
            let cur_payload = out.len() - RAFT_FRAME_HEADER_LEN;
            if cur_payload > MAX_RAFT_FRAME_PAYLOAD as usize {
                return Err(RaftWireError::FrameTooLarge {
                    len: u32::try_from(cur_payload).unwrap_or(u32::MAX),
                    max: MAX_RAFT_FRAME_PAYLOAD,
                });
            }
        }
        debug_assert_eq!(written, count);

        let payload_len = (out.len() - RAFT_FRAME_HEADER_LEN) as u32;
        let hdr = RaftFrameHeader {
            version: RAFT_WIRE_VERSION,
            msg_type: MSG_APPEND_ENTRIES,
            payload_len,
        };
        out[..RAFT_FRAME_HEADER_LEN].copy_from_slice(&hdr.encode());
        Ok(out)
    }

    /// Encode this RPC with its 12-byte [`RaftFrameHeader`].
    pub fn encode_frame(&self) -> Result<Vec<u8>, RaftWireError> {
        let cap_hint = match self {
            Self::AppendEntries { entries, .. } => {
                64 + entries
                    .iter()
                    .map(|e| MIN_LOG_ENTRY_WIRE_LEN + e.payload.len())
                    .sum::<usize>()
            }
            Self::InstallSnapshot { data, .. } => 128 + data.len(),
            _ => 72,
        };
        if cap_hint > (MAX_RAFT_FRAME_PAYLOAD as usize).saturating_add(1024) {
            return Err(RaftWireError::FrameTooLarge {
                len: u32::try_from(cap_hint).unwrap_or(u32::MAX),
                max: MAX_RAFT_FRAME_PAYLOAD,
            });
        }

        let mut out = Vec::with_capacity(RAFT_FRAME_HEADER_LEN + cap_hint.min(1024 * 1024));
        out.resize(RAFT_FRAME_HEADER_LEN, 0);

        let msg_type = match self {
            Self::PreVote {
                next_term,
                candidate_id,
                last_log_index,
                last_log_term,
            } => {
                out.extend_from_slice(&next_term.0.to_le_bytes());
                out.extend_from_slice(&candidate_id.to_le_bytes());
                out.extend_from_slice(&last_log_index.to_le_bytes());
                out.extend_from_slice(&last_log_term.0.to_le_bytes());
                MSG_PRE_VOTE
            }
            Self::PreVoteResp {
                term,
                from,
                vote_granted,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*vote_granted));
                MSG_PRE_VOTE_RESP
            }
            Self::RequestVote {
                term,
                candidate_id,
                last_log_index,
                last_log_term,
                force,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&candidate_id.to_le_bytes());
                out.extend_from_slice(&last_log_index.to_le_bytes());
                out.extend_from_slice(&last_log_term.0.to_le_bytes());
                if *force {
                    MSG_FORCE_REQUEST_VOTE
                } else {
                    MSG_REQUEST_VOTE
                }
            }
            Self::RequestVoteResp {
                term,
                from,
                vote_granted,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*vote_granted));
                MSG_REQUEST_VOTE_RESP
            }
            Self::TimeoutNow { term, from } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                MSG_TIMEOUT_NOW
            }
            Self::AppendEntries {
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                leader_commit,
                read_ctx,
                entries,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&leader_id.to_le_bytes());
                out.extend_from_slice(&prev_log_index.to_le_bytes());
                out.extend_from_slice(&prev_log_term.0.to_le_bytes());
                out.extend_from_slice(&leader_commit.to_le_bytes());
                out.extend_from_slice(&read_ctx.to_le_bytes());
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for entry in entries {
                    out.extend_from_slice(&entry.index.to_le_bytes());
                    out.extend_from_slice(&entry.term.0.to_le_bytes());
                    out.push(entry.kind as u8);
                    let plen = u32::try_from(entry.payload.len()).map_err(|_| {
                        RaftWireError::FrameTooLarge {
                            len: u32::MAX,
                            max: MAX_RAFT_FRAME_PAYLOAD,
                        }
                    })?;
                    out.extend_from_slice(&plen.to_le_bytes());
                    out.extend_from_slice(&entry.payload);
                }
                MSG_APPEND_ENTRIES
            }
            Self::AppendEntriesResp {
                term,
                from,
                success,
                match_index,
                conflict_term,
                conflict_index,
                read_ctx,
                stopped,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*success));
                out.extend_from_slice(&match_index.to_le_bytes());
                out.extend_from_slice(&conflict_term.0.to_le_bytes());
                out.extend_from_slice(&conflict_index.to_le_bytes());
                out.extend_from_slice(&read_ctx.to_le_bytes());
                out.push(u8::from(*stopped));
                MSG_APPEND_ENTRIES_RESP
            }
            Self::InstallSnapshot {
                term,
                leader_id,
                last_included_index,
                last_included_term,
                config,
                offset,
                done,
                data,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&leader_id.to_le_bytes());
                out.extend_from_slice(&last_included_index.to_le_bytes());
                out.extend_from_slice(&last_included_term.0.to_le_bytes());
                let is_legacy_single = *offset == 0 && *done;
                if !is_legacy_single {
                    out.extend_from_slice(&offset.to_le_bytes());
                    out.push(u8::from(*done));
                }
                let cfg_bytes = config.encode();
                let cfg_len =
                    u32::try_from(cfg_bytes.len()).map_err(|_| RaftWireError::FrameTooLarge {
                        len: u32::MAX,
                        max: MAX_RAFT_FRAME_PAYLOAD,
                    })?;
                out.extend_from_slice(&cfg_len.to_le_bytes());
                out.extend_from_slice(&cfg_bytes);
                let data_len =
                    u32::try_from(data.len()).map_err(|_| RaftWireError::FrameTooLarge {
                        len: u32::MAX,
                        max: MAX_RAFT_FRAME_PAYLOAD,
                    })?;
                out.extend_from_slice(&data_len.to_le_bytes());
                out.extend_from_slice(data);
                if is_legacy_single {
                    MSG_INSTALL_SNAPSHOT
                } else {
                    MSG_INSTALL_SNAPSHOT_CHUNK
                }
            }
            Self::InstallSnapshotResp {
                term,
                from,
                success,
                match_index,
                next_offset,
            } => {
                out.extend_from_slice(&term.0.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*success));
                out.extend_from_slice(&match_index.to_le_bytes());
                if *next_offset == 0 {
                    MSG_INSTALL_SNAPSHOT_RESP
                } else {
                    out.extend_from_slice(&next_offset.to_le_bytes());
                    MSG_INSTALL_SNAPSHOT_CHUNK_RESP
                }
            }
        };

        let payload_len = out.len() - RAFT_FRAME_HEADER_LEN;
        if payload_len > MAX_RAFT_FRAME_PAYLOAD as usize {
            return Err(RaftWireError::FrameTooLarge {
                len: u32::try_from(payload_len).unwrap_or(u32::MAX),
                max: MAX_RAFT_FRAME_PAYLOAD,
            });
        }
        let hdr = RaftFrameHeader {
            version: RAFT_WIRE_VERSION,
            msg_type,
            payload_len: payload_len as u32,
        };
        out[..RAFT_FRAME_HEADER_LEN].copy_from_slice(&hdr.encode());
        Ok(out)
    }

    /// Decode an RPC payload given its header `msg_type`.
    pub fn decode_payload(msg_type: u16, payload: &[u8]) -> Result<Self, WireError> {
        let mut cur = Cursor::new(payload);
        let msg = match msg_type {
            MSG_PRE_VOTE => Self::PreVote {
                next_term: LeaderTerm(cur.read_u64()?),
                candidate_id: cur.read_u64()?,
                last_log_index: cur.read_u64()?,
                last_log_term: LeaderTerm(cur.read_u64()?),
            },
            MSG_PRE_VOTE_RESP => Self::PreVoteResp {
                term: LeaderTerm(cur.read_u64()?),
                from: cur.read_u64()?,
                vote_granted: cur.read_bool("pre_vote_resp.vote_granted")?,
            },
            MSG_REQUEST_VOTE | MSG_FORCE_REQUEST_VOTE => Self::RequestVote {
                term: LeaderTerm(cur.read_u64()?),
                candidate_id: cur.read_u64()?,
                last_log_index: cur.read_u64()?,
                last_log_term: LeaderTerm(cur.read_u64()?),
                force: msg_type == MSG_FORCE_REQUEST_VOTE,
            },
            MSG_REQUEST_VOTE_RESP => Self::RequestVoteResp {
                term: LeaderTerm(cur.read_u64()?),
                from: cur.read_u64()?,
                vote_granted: cur.read_bool("request_vote_resp.vote_granted")?,
            },
            MSG_TIMEOUT_NOW => Self::TimeoutNow {
                term: LeaderTerm(cur.read_u64()?),
                from: cur.read_u64()?,
            },
            MSG_APPEND_ENTRIES => {
                let term = LeaderTerm(cur.read_u64()?);
                let leader_id = cur.read_u64()?;
                let prev_log_index = cur.read_u64()?;
                let prev_log_term = LeaderTerm(cur.read_u64()?);
                let leader_commit = cur.read_u64()?;
                let read_ctx = cur.read_u64()?;
                let count = cur.read_u32()? as usize;
                let min_bytes = count
                    .checked_mul(MIN_LOG_ENTRY_WIRE_LEN)
                    .ok_or(WireError::InvalidField("append_entries.count"))?;
                if min_bytes > cur.remaining() {
                    return Err(WireError::BufferTooShort {
                        expected: min_bytes,
                        actual: cur.remaining(),
                    });
                }
                let mut entries = Vec::with_capacity(count.min(MAX_INITIAL_VEC_CAP));
                for _ in 0..count {
                    let index = cur.read_u64()?;
                    let e_term = LeaderTerm(cur.read_u64()?);
                    let kind = EntryKind::from_u8(cur.read_u8()?)?;
                    let len = cur.read_u32()? as usize;
                    let data = cur.read_slice(len)?.to_vec();
                    entries.push(LogEntry {
                        index,
                        term: e_term,
                        kind,
                        payload: data,
                    });
                }
                Self::AppendEntries {
                    term,
                    leader_id,
                    prev_log_index,
                    prev_log_term,
                    leader_commit,
                    read_ctx,
                    entries,
                }
            }
            MSG_APPEND_ENTRIES_RESP => Self::AppendEntriesResp {
                term: LeaderTerm(cur.read_u64()?),
                from: cur.read_u64()?,
                success: cur.read_bool("append_entries_resp.success")?,
                match_index: cur.read_u64()?,
                conflict_term: LeaderTerm(cur.read_u64()?),
                conflict_index: cur.read_u64()?,
                read_ctx: cur.read_u64()?,
                stopped: cur.read_bool("append_entries_resp.stopped")?,
            },
            MSG_INSTALL_SNAPSHOT | MSG_INSTALL_SNAPSHOT_CHUNK => {
                let term = LeaderTerm(cur.read_u64()?);
                let leader_id = cur.read_u64()?;
                let last_included_index = cur.read_u64()?;
                let last_included_term = LeaderTerm(cur.read_u64()?);
                let (offset, done) = if msg_type == MSG_INSTALL_SNAPSHOT_CHUNK {
                    let offset = cur.read_u64()?;
                    let done = cur.read_bool("install_snapshot.done")?;
                    (offset, done)
                } else {
                    (0, true)
                };
                let cfg_len = cur.read_u32()? as usize;
                let cfg_slice = cur.read_slice(cfg_len)?;
                let config = ClusterConfig::decode(cfg_slice)?;
                let data_len = cur.read_u32()? as usize;
                let data = cur.read_slice(data_len)?.to_vec();
                Self::InstallSnapshot {
                    term,
                    leader_id,
                    last_included_index,
                    last_included_term,
                    config,
                    offset,
                    done,
                    data,
                }
            }
            MSG_INSTALL_SNAPSHOT_RESP | MSG_INSTALL_SNAPSHOT_CHUNK_RESP => {
                let term = LeaderTerm(cur.read_u64()?);
                let from = cur.read_u64()?;
                let success = cur.read_bool("install_snapshot_resp.success")?;
                let match_index = cur.read_u64()?;
                let next_offset = if msg_type == MSG_INSTALL_SNAPSHOT_CHUNK_RESP {
                    cur.read_u64()?
                } else {
                    0
                };
                Self::InstallSnapshotResp {
                    term,
                    from,
                    success,
                    match_index,
                    next_offset,
                }
            }
            other => {
                return Err(WireError::InvalidDiscriminant {
                    field: "raft.msg_type",
                    value: u64::from(other),
                });
            }
        };
        if cur.remaining() != 0 {
            return Err(WireError::TrailingBytes(cur.remaining()));
        }
        Ok(msg)
    }
}

/// Write a framed [`RaftRpc`] to `writer`.
pub fn write_raft_frame<W: Write>(writer: &mut W, rpc: &RaftRpc) -> Result<(), RaftWireError> {
    let bytes = rpc.encode_frame()?;
    writer.write_all(&bytes)?;
    Ok(())
}

/// Stream-safely read one framed [`RaftRpc`] from `reader`.
///
/// Never pre-allocates `header.payload_len` upfront; allocates at most 64 KiB
/// initially and reads via `reader.take(payload_len).read_to_end(...)`,
/// returning `UnexpectedEof` if the stream terminates short.
pub fn read_raft_frame<R: Read>(reader: &mut R) -> Result<RaftRpc, RaftWireError> {
    let mut hdr_buf = [0u8; RAFT_FRAME_HEADER_LEN];
    reader.read_exact(&mut hdr_buf)?;
    let hdr = RaftFrameHeader::decode(&hdr_buf)?;
    if hdr.payload_len > MAX_RAFT_FRAME_PAYLOAD {
        return Err(RaftWireError::FrameTooLarge {
            len: hdr.payload_len,
            max: MAX_RAFT_FRAME_PAYLOAD,
        });
    }
    let expected_len = hdr.payload_len as usize;
    let mut payload = Vec::with_capacity(expected_len.min(INITIAL_READ_CAP));
    if expected_len > 0 {
        let mut limited = reader.take(u64::from(hdr.payload_len));
        limited.read_to_end(&mut payload)?;
        if payload.len() != expected_len {
            return Err(RaftWireError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "truncated raft frame payload: expected {expected_len}, got {}",
                    payload.len()
                ),
            )));
        }
    }
    Ok(RaftRpc::decode_payload(hdr.msg_type, &payload)?)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_slice(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError::BufferTooShort {
            expected: usize::MAX,
            actual: self.buf.len(),
        })?;
        if end > self.buf.len() {
            return Err(WireError::BufferTooShort {
                expected: end,
                actual: self.buf.len(),
            });
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        Ok(self.read_slice(N)?.try_into().unwrap())
    }

    fn read_u8(&mut self) -> Result<u8, WireError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_bool(&mut self, field: &'static str) -> Result<bool, WireError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(WireError::InvalidDiscriminant {
                field,
                value: u64::from(other),
            }),
        }
    }

    fn read_u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raft_rpc_round_trips_all_variants() {
        let cfg = ClusterConfig {
            voters: vec![1, 2, 3],
            learners: vec![4],
            addrs: vec![
                (1, "127.0.0.1:1001".parse().unwrap()),
                (2, "[::1]:1002".parse().unwrap()),
                (3, "127.0.0.1:1003".parse().unwrap()),
                (4, "127.0.0.1:1004".parse().unwrap()),
            ],
        };
        let messages = vec![
            RaftRpc::PreVote {
                next_term: LeaderTerm(4),
                candidate_id: 2,
                last_log_index: 99,
                last_log_term: LeaderTerm(3),
            },
            RaftRpc::PreVoteResp {
                term: LeaderTerm(4),
                from: 1,
                vote_granted: true,
            },
            RaftRpc::RequestVote {
                term: LeaderTerm(5),
                candidate_id: 3,
                last_log_index: 100,
                last_log_term: LeaderTerm(4),
                force: false,
            },
            RaftRpc::RequestVote {
                term: LeaderTerm(6),
                candidate_id: 2,
                last_log_index: 101,
                last_log_term: LeaderTerm(5),
                force: true,
            },
            RaftRpc::TimeoutNow {
                term: LeaderTerm(5),
                from: 1,
            },
            RaftRpc::RequestVoteResp {
                term: LeaderTerm(5),
                from: 2,
                vote_granted: false,
            },
            RaftRpc::AppendEntries {
                term: LeaderTerm(5),
                leader_id: 3,
                prev_log_index: 10,
                prev_log_term: LeaderTerm(4),
                leader_commit: 9,
                read_ctx: 42,
                entries: vec![
                    LogEntry {
                        index: 11,
                        term: LeaderTerm(5),
                        kind: EntryKind::Noop,
                        payload: Vec::new(),
                    },
                    LogEntry {
                        index: 12,
                        term: LeaderTerm(5),
                        kind: EntryKind::Normal,
                        payload: b"hello".to_vec(),
                    },
                    LogEntry {
                        index: 13,
                        term: LeaderTerm(5),
                        kind: EntryKind::ConfChange,
                        payload: cfg.encode(),
                    },
                ],
            },
            RaftRpc::AppendEntriesResp {
                term: LeaderTerm(5),
                from: 1,
                success: true,
                match_index: 13,
                conflict_term: LeaderTerm(0),
                conflict_index: 0,
                read_ctx: 42,
                stopped: false,
            },
            RaftRpc::InstallSnapshot {
                term: LeaderTerm(6),
                leader_id: 3,
                last_included_index: 50,
                last_included_term: LeaderTerm(5),
                config: cfg.clone(),
                offset: 0,
                done: true,
                data: vec![0xAA; 128],
            },
            RaftRpc::InstallSnapshot {
                term: LeaderTerm(6),
                leader_id: 3,
                last_included_index: 50,
                last_included_term: LeaderTerm(5),
                config: cfg.clone(),
                offset: 0,
                done: false,
                data: vec![0xBB; 64],
            },
            RaftRpc::InstallSnapshot {
                term: LeaderTerm(6),
                leader_id: 3,
                last_included_index: 50,
                last_included_term: LeaderTerm(5),
                config: cfg,
                offset: 64,
                done: true,
                data: vec![0xCC; 64],
            },
            RaftRpc::InstallSnapshotResp {
                term: LeaderTerm(6),
                from: 4,
                success: true,
                match_index: 50,
                next_offset: 0,
            },
            RaftRpc::InstallSnapshotResp {
                term: LeaderTerm(6),
                from: 4,
                success: true,
                match_index: 0,
                next_offset: 4096,
            },
        ];

        for msg in messages {
            let mut wire = Vec::new();
            write_raft_frame(&mut wire, &msg).expect("encode");
            let decoded = read_raft_frame(&mut &wire[..]).expect("decode");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn frame_of_the_previous_wire_version_is_refused() {
        let rpc = RaftRpc::RequestVote {
            term: LeaderTerm(1),
            candidate_id: 1,
            last_log_index: 0,
            last_log_term: LeaderTerm(0),
            force: false,
        };
        let mut frame = rpc.encode_frame().expect("encode");
        assert_eq!(frame[4..6], 3u16.to_le_bytes());
        assert_eq!(read_raft_frame(&mut &frame[..]).expect("decode"), rpc);

        frame[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(
            read_raft_frame(&mut &frame[..]),
            Err(RaftWireError::Wire(WireError::UnsupportedVersion(2)))
        ));
    }

    #[test]
    fn truncated_max_payload_header_fails_eof_without_oom() {
        let hdr = RaftFrameHeader {
            version: RAFT_WIRE_VERSION,
            msg_type: MSG_APPEND_ENTRIES,
            payload_len: MAX_RAFT_FRAME_PAYLOAD,
        };
        let mut bytes = hdr.encode().to_vec();
        bytes.extend_from_slice(&[0u8; 16]);
        let err = read_raft_frame(&mut &bytes[..]).unwrap_err();
        assert!(matches!(
            err,
            RaftWireError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn zero_copy_append_entries_matches_standard_encoder() {
        let entries = vec![
            LogEntry {
                index: 1,
                term: LeaderTerm(2),
                kind: EntryKind::Normal,
                payload: vec![1, 2, 3, 4],
            },
            LogEntry {
                index: 2,
                term: LeaderTerm(2),
                kind: EntryKind::Noop,
                payload: Vec::new(),
            },
        ];
        let fast = RaftRpc::encode_append_entries_from_iter(
            LeaderTerm(2),
            1,
            0,
            LeaderTerm(0),
            0,
            7,
            entries.iter(),
            entries.len(),
            4,
        )
        .unwrap();
        let std_msg = RaftRpc::AppendEntries {
            term: LeaderTerm(2),
            leader_id: 1,
            prev_log_index: 0,
            prev_log_term: LeaderTerm(0),
            leader_commit: 0,
            read_ctx: 7,
            entries,
        };
        assert_eq!(fast, std_msg.encode_frame().unwrap());
    }

    #[test]
    fn cluster_config_validation_rejects_invalid_inputs_and_remove_prunes_addrs() {
        let addr1: SocketAddr = "127.0.0.1:9001".parse().unwrap();
        let addr2: SocketAddr = "127.0.0.1:9002".parse().unwrap();

        assert!(ClusterConfig::try_voters_only(vec![]).is_err());
        assert!(ClusterConfig::try_voters_only(vec![(0, addr1)]).is_err());
        assert!(ClusterConfig::try_voters_only(vec![(1, addr1), (1, addr2)]).is_err());

        // Wire decode must reject empty voters, zero IDs, duplicate voters/learners, and overlap.
        let invalid_cfgs = [
            ClusterConfig {
                voters: vec![],
                learners: vec![],
                addrs: vec![],
            },
            ClusterConfig {
                voters: vec![0, 1],
                learners: vec![],
                addrs: vec![(1, addr1)],
            },
            ClusterConfig {
                voters: vec![1, 1],
                learners: vec![],
                addrs: vec![(1, addr1)],
            },
            ClusterConfig {
                voters: vec![1],
                learners: vec![0],
                addrs: vec![(1, addr1)],
            },
            ClusterConfig {
                voters: vec![1],
                learners: vec![2, 2],
                addrs: vec![(1, addr1), (2, addr2)],
            },
            ClusterConfig {
                voters: vec![1],
                learners: vec![1],
                addrs: vec![(1, addr1)],
            },
            ClusterConfig {
                voters: vec![1],
                learners: vec![],
                addrs: vec![(0, addr1)],
            },
        ];
        for bad in invalid_cfgs {
            let encoded = bad.encode();
            assert!(
                ClusterConfig::decode(&encoded).is_err(),
                "must reject invalid ClusterConfig: {bad:?}"
            );
        }

        // RemoveVoter must prune the removed voter from both voters and addrs.
        let cfg = ClusterConfig::voters_only(vec![(1, addr1), (2, addr2)]);
        let after = cfg
            .apply_change(&ConfChange::RemoveVoter { node_id: 2 })
            .expect("remove voter 2");
        assert_eq!(after.voters, vec![1]);
        assert!(after.addr_of(2).is_none());
        assert_eq!(after.addr_of(1), Some(addr1));
    }
}
