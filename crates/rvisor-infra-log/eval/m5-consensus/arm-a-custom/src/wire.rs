#![forbid(unsafe_code)]

//! Compact little-endian binary wire framing for Arm A Raft RPCs.
//!
//! Zero external dependencies (no serde, no protobuf). Encodes each RPC directly
//! into a length-prefixed contiguous byte buffer.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub type NodeId = u64;

/// Discriminant for replicated log entries.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum EntryKind {
    /// Application batch payload (e.g., packed 256B creates, 64B placements/exits,
    /// membership ops, or volume metadata ops).
    Normal = 0,
    /// Leader commit barrier appended on election (Raft §5.4.2 / §8).
    Noop = 1,
    /// Cluster membership configuration (`ClusterConfig` bytes).
    Config = 2,
}

impl EntryKind {
    fn from_u8(v: u8) -> io::Result<Self> {
        match v {
            0 => Ok(Self::Normal),
            1 => Ok(Self::Noop),
            2 => Ok(Self::Config),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid EntryKind: {other}"),
            )),
        }
    }
}

/// Replicated Raft log entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogEntry {
    pub term: u64,
    pub index: u64,
    pub kind: EntryKind,
    pub payload: Vec<u8>,
}

/// Dynamic cluster membership configuration (voters + non-voting learners + peer endpoints).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClusterConfig {
    pub voters: Vec<NodeId>,
    pub learners: Vec<NodeId>,
    pub addrs: Vec<(NodeId, SocketAddr)>,
}

impl ClusterConfig {
    pub fn quorum_size(&self) -> usize {
        self.voters.len() / 2 + 1
    }

    pub fn is_voter(&self, id: NodeId) -> bool {
        self.voters.contains(&id)
    }

    pub fn is_learner(&self, id: NodeId) -> bool {
        self.learners.contains(&id)
    }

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

    pub fn addr_of(&self, id: NodeId) -> Option<SocketAddr> {
        self.addrs
            .iter()
            .find(|&&(nid, _)| nid == id)
            .map(|&(_, a)| a)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            12 + self.voters.len() * 8 + self.learners.len() * 8 + self.addrs.len() * 14,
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
            let ip = match addr.ip() {
                IpAddr::V4(v4) => v4.octets(),
                IpAddr::V6(_) => [127, 0, 0, 1],
            };
            out.extend_from_slice(&ip);
            out.extend_from_slice(&addr.port().to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut cur = Cursor::new(bytes);
        let nv = cur.read_u32()? as usize;
        let nl = cur.read_u32()? as usize;
        let na = cur.read_u32()? as usize;
        let mut voters = Vec::with_capacity(nv);
        for _ in 0..nv {
            voters.push(cur.read_u64()?);
        }
        let mut learners = Vec::with_capacity(nl);
        for _ in 0..nl {
            learners.push(cur.read_u64()?);
        }
        let mut addrs = Vec::with_capacity(na);
        for _ in 0..na {
            let id = cur.read_u64()?;
            let ip = cur.read_bytes(4)?;
            let port = cur.read_u16()?;
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3])), port);
            addrs.push((id, addr));
        }
        Ok(Self {
            voters,
            learners,
            addrs,
        })
    }
}

/// Wire RPC messages exchanged between Raft nodes over loopback TCP.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RaftMessage {
    RequestVote {
        term: u64,
        candidate_id: NodeId,
        last_log_index: u64,
        last_log_term: u64,
    },
    RequestVoteReply {
        term: u64,
        from: NodeId,
        vote_granted: bool,
    },
    AppendEntries {
        term: u64,
        leader_id: NodeId,
        prev_log_index: u64,
        prev_log_term: u64,
        leader_commit: u64,
        entries: Vec<LogEntry>,
    },
    AppendEntriesReply {
        term: u64,
        from: NodeId,
        success: bool,
        match_index: u64,
        conflict_term: u64,
        conflict_index: u64,
    },
    InstallSnapshot {
        term: u64,
        leader_id: NodeId,
        last_included_index: u64,
        last_included_term: u64,
        config: ClusterConfig,
        data: Vec<u8>,
    },
    InstallSnapshotReply {
        term: u64,
        from: NodeId,
        success: bool,
        match_index: u64,
    },
}

const MSG_REQUEST_VOTE: u8 = 1;
const MSG_REQUEST_VOTE_REPLY: u8 = 2;
const MSG_APPEND_ENTRIES: u8 = 3;
const MSG_APPEND_ENTRIES_REPLY: u8 = 4;
const MSG_INSTALL_SNAPSHOT: u8 = 5;
const MSG_INSTALL_SNAPSHOT_REPLY: u8 = 6;

impl RaftMessage {
    /// Encode an `AppendEntries` frame directly from borrowed `LogEntry` references
    /// without cloning entry payloads.
    #[allow(clippy::too_many_arguments)]
    pub fn encode_append_entries_from_iter<'a, I>(
        term: u64,
        leader_id: NodeId,
        prev_log_index: u64,
        prev_log_term: u64,
        leader_commit: u64,
        entries: I,
        count: usize,
        payload_bytes_hint: usize,
    ) -> Vec<u8>
    where
        I: IntoIterator<Item = &'a LogEntry>,
    {
        let mut out = Vec::with_capacity(64 + count * 21 + payload_bytes_hint);
        out.extend_from_slice(&0u32.to_le_bytes());
        out.push(MSG_APPEND_ENTRIES);
        out.extend_from_slice(&term.to_le_bytes());
        out.extend_from_slice(&leader_id.to_le_bytes());
        out.extend_from_slice(&prev_log_index.to_le_bytes());
        out.extend_from_slice(&prev_log_term.to_le_bytes());
        out.extend_from_slice(&leader_commit.to_le_bytes());
        out.extend_from_slice(&(count as u32).to_le_bytes());
        for entry in entries {
            out.extend_from_slice(&entry.term.to_le_bytes());
            out.extend_from_slice(&entry.index.to_le_bytes());
            out.push(entry.kind as u8);
            out.extend_from_slice(&(entry.payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&entry.payload);
        }
        let body_len = (out.len() - 4) as u32;
        out[0..4].copy_from_slice(&body_len.to_le_bytes());
        out
    }

    /// Encode as `[frame_len: u32][msg_type: u8][body...]`.
    pub fn encode_frame(&self) -> Vec<u8> {
        let cap = match self {
            Self::AppendEntries { entries, .. } => {
                64 + entries.iter().map(|e| 21 + e.payload.len()).sum::<usize>()
            }
            Self::InstallSnapshot { data, .. } => 128 + data.len(),
            _ => 64,
        };
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&0u32.to_le_bytes()); // placeholder length
        match self {
            Self::RequestVote {
                term,
                candidate_id,
                last_log_index,
                last_log_term,
            } => {
                out.push(MSG_REQUEST_VOTE);
                out.extend_from_slice(&term.to_le_bytes());
                out.extend_from_slice(&candidate_id.to_le_bytes());
                out.extend_from_slice(&last_log_index.to_le_bytes());
                out.extend_from_slice(&last_log_term.to_le_bytes());
            }
            Self::RequestVoteReply {
                term,
                from,
                vote_granted,
            } => {
                out.push(MSG_REQUEST_VOTE_REPLY);
                out.extend_from_slice(&term.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*vote_granted));
            }
            Self::AppendEntries {
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                leader_commit,
                entries,
            } => {
                out.push(MSG_APPEND_ENTRIES);
                out.extend_from_slice(&term.to_le_bytes());
                out.extend_from_slice(&leader_id.to_le_bytes());
                out.extend_from_slice(&prev_log_index.to_le_bytes());
                out.extend_from_slice(&prev_log_term.to_le_bytes());
                out.extend_from_slice(&leader_commit.to_le_bytes());
                out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
                for entry in entries {
                    out.extend_from_slice(&entry.term.to_le_bytes());
                    out.extend_from_slice(&entry.index.to_le_bytes());
                    out.push(entry.kind as u8);
                    out.extend_from_slice(&(entry.payload.len() as u32).to_le_bytes());
                    out.extend_from_slice(&entry.payload);
                }
            }
            Self::AppendEntriesReply {
                term,
                from,
                success,
                match_index,
                conflict_term,
                conflict_index,
            } => {
                out.push(MSG_APPEND_ENTRIES_REPLY);
                out.extend_from_slice(&term.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*success));
                out.extend_from_slice(&match_index.to_le_bytes());
                out.extend_from_slice(&conflict_term.to_le_bytes());
                out.extend_from_slice(&conflict_index.to_le_bytes());
            }
            Self::InstallSnapshot {
                term,
                leader_id,
                last_included_index,
                last_included_term,
                config,
                data,
            } => {
                out.push(MSG_INSTALL_SNAPSHOT);
                out.extend_from_slice(&term.to_le_bytes());
                out.extend_from_slice(&leader_id.to_le_bytes());
                out.extend_from_slice(&last_included_index.to_le_bytes());
                out.extend_from_slice(&last_included_term.to_le_bytes());
                let cfg_bytes = config.encode();
                out.extend_from_slice(&(cfg_bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(&cfg_bytes);
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(data);
            }
            Self::InstallSnapshotReply {
                term,
                from,
                success,
                match_index,
            } => {
                out.push(MSG_INSTALL_SNAPSHOT_REPLY);
                out.extend_from_slice(&term.to_le_bytes());
                out.extend_from_slice(&from.to_le_bytes());
                out.push(u8::from(*success));
                out.extend_from_slice(&match_index.to_le_bytes());
            }
        }
        let body_len = (out.len() - 4) as u32;
        out[0..4].copy_from_slice(&body_len.to_le_bytes());
        out
    }

    /// Decode message body (after reading the 4-byte frame length).
    pub fn decode_body(body: &[u8]) -> io::Result<Self> {
        let mut cur = Cursor::new(body);
        let msg_type = cur.read_u8()?;
        match msg_type {
            MSG_REQUEST_VOTE => Ok(Self::RequestVote {
                term: cur.read_u64()?,
                candidate_id: cur.read_u64()?,
                last_log_index: cur.read_u64()?,
                last_log_term: cur.read_u64()?,
            }),
            MSG_REQUEST_VOTE_REPLY => Ok(Self::RequestVoteReply {
                term: cur.read_u64()?,
                from: cur.read_u64()?,
                vote_granted: cur.read_u8()? != 0,
            }),
            MSG_APPEND_ENTRIES => {
                let term = cur.read_u64()?;
                let leader_id = cur.read_u64()?;
                let prev_log_index = cur.read_u64()?;
                let prev_log_term = cur.read_u64()?;
                let leader_commit = cur.read_u64()?;
                let count = cur.read_u32()? as usize;
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let e_term = cur.read_u64()?;
                    let e_index = cur.read_u64()?;
                    let kind = EntryKind::from_u8(cur.read_u8()?)?;
                    let len = cur.read_u32()? as usize;
                    let payload = cur.read_bytes(len)?.to_vec();
                    entries.push(LogEntry {
                        term: e_term,
                        index: e_index,
                        kind,
                        payload,
                    });
                }
                Ok(Self::AppendEntries {
                    term,
                    leader_id,
                    prev_log_index,
                    prev_log_term,
                    leader_commit,
                    entries,
                })
            }
            MSG_APPEND_ENTRIES_REPLY => Ok(Self::AppendEntriesReply {
                term: cur.read_u64()?,
                from: cur.read_u64()?,
                success: cur.read_u8()? != 0,
                match_index: cur.read_u64()?,
                conflict_term: cur.read_u64()?,
                conflict_index: cur.read_u64()?,
            }),
            MSG_INSTALL_SNAPSHOT => {
                let term = cur.read_u64()?;
                let leader_id = cur.read_u64()?;
                let last_included_index = cur.read_u64()?;
                let last_included_term = cur.read_u64()?;
                let cfg_len = cur.read_u32()? as usize;
                let cfg_bytes = cur.read_bytes(cfg_len)?;
                let config = ClusterConfig::decode(cfg_bytes)?;
                let data_len = cur.read_u32()? as usize;
                let data = cur.read_bytes(data_len)?.to_vec();
                Ok(Self::InstallSnapshot {
                    term,
                    leader_id,
                    last_included_index,
                    last_included_term,
                    config,
                    data,
                })
            }
            MSG_INSTALL_SNAPSHOT_REPLY => Ok(Self::InstallSnapshotReply {
                term: cur.read_u64()?,
                from: cur.read_u64()?,
                success: cur.read_u8()? != 0,
                match_index: cur.read_u64()?,
            }),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown raft msg type {other}"),
            )),
        }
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

    fn read_bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated wire frame",
            ));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn read_u8(&mut self) -> io::Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }
}
