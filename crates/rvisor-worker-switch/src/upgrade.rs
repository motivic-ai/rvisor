//! Switch-wide two-phase blue-green live self-upgrade over Unix domain sockets
//! (`SCM_RIGHTS` + `SO_PEERCRED`, Roadmap Step 10 / M8).
//!
//! Allows a running [`Switch`] to hand over all live sandboxes — their [`SharedMemNicPort`]
//! shared-memory rings, monotonic `VirtNicFrameHeader::seq`, registration metadata, egress
//! policy, learned DNS/flow [`crate::ExportedSandboxState`], lease deadlines, and
//! [`crate::LocationCache`] entries — to a standby [`Switch`] with:
//! - **Zero dropped or replayed frames** on commit while wardens stay running and untouched;
//! - **Zero shared-memory writes** on abort/rollback;
//! - **Fail-closed authentication**: `SO_PEERCRED` peer UID verification plus constant-time
//!   HMAC-SHA256 (`ring::hmac`) over both Phase 1 prepare and Phase 2 commit messages using
//!   `SwitchConfig::policy_token_key`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use ring::hmac;
use rvisor_protocol::{JobId, PlacementEpoch, TenantId, WorkerId};
use rvisor_ring::{PeerCred, RingError, peer_cred, recv_all_fds, send_all_fds};

use crate::dns::{AliasDirectory, UpstreamResolver};
use crate::location::{
    LocationEntry, LocationLookup, MAX_DNS_LABEL_LEN, MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, MeshNames,
    MeshSet, MeshSetError,
};
use crate::policy::{
    CidrProto, CidrRule, DedicatedIngressIp, DomainPattern, DomainRule, EgressBlock, EgressPolicy,
    IpCidr, PortRange, RuleAction,
};
use crate::ratelimit::RateLimits;
use crate::shm_nic::{SharedMemNicPort, ShmNicError, StandbySwitchShmNicPort};
use crate::switch::{
    EgressSink, ImportedSandboxState, MonotonicClock, SandboxRegistration, Switch, SwitchConfig,
    SwitchError,
};
use crate::tunnel::{TunnelTransport, UdpTunnelTransport};

/// Wire magic bytes for switch live-upgrade control messages (`"RVSU"`).
pub const SWITCH_UPGRADE_MAGIC: [u8; 4] = *b"RVSU";

/// Wire protocol version for switch live-upgrade control messages.
///
/// Version 9 has the bytes of version 8. It exists because the worker's rule for a sandbox's
/// home network changed from its tenant's id to `JobId::private_network_id`: a switch that
/// holds sandboxes registered under the old rule must not hand them to one that registers
/// under the new, where a tenant's id can equal another job's own.
///
/// Version 10 adds each sandbox's registration generation to its prepare and commit records.
pub const SWITCH_UPGRADE_VERSION: u16 = 10;

const MSG_PHASE1_PREPARE: u8 = 1;
const MSG_PHASE2_COMMIT: u8 = 2;

const ENVELOPE_HEADER_LEN: usize = 8;
const HMAC_TAG_LEN: usize = 32;

const MAX_UPGRADE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_UPGRADE_SANDBOXES: usize = 65_536;
const MAX_UPGRADE_LOCATIONS: usize = 262_144;
const MAX_EGRESS_BLOCKS_PER_SANDBOX: usize = 1024;
const MAX_DEDICATED_IPS_PER_SANDBOX: usize = 1024;
const MAX_POLICY_RULES: usize = 4096;
const MAX_DOMAIN_LEN: usize = 512;
const MAX_STATE_TOKEN_LEN: usize = 4 * 1024 * 1024;

/// Peer credential policy enforced on the Unix domain socket during switch live upgrade.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum UpgradePeerPolicy {
    /// Require the peer's kernel-authenticated UID (`SO_PEERCRED`) to match this process's UID.
    #[default]
    SameUid,
    /// Require the peer's kernel-authenticated UID to equal the specified UID.
    ExactUid(u32),
    /// Accept any peer UID (relying on socket permissions and HMAC-SHA256 authentication).
    AnyPeer,
}

/// Errors returned by switch live self-upgrade operations.
#[derive(Debug)]
pub enum SwitchUpgradeError {
    /// Shared-memory NIC handover error.
    ShmNic(ShmNicError),
    /// Underlying `rvisor-ring` fd-passing or peer-credential error.
    Ring(RingError),
    /// Target switch construction or sandbox registration error.
    Switch(SwitchError),
    /// Peer UID did not satisfy [`UpgradePeerPolicy`].
    UnauthorizedPeer { peer: PeerCred, expected_uid: u32 },
    /// HMAC-SHA256 verification failed on a prepare or commit bundle.
    AuthFailed,
    /// Malformed, truncated, or out-of-bounds upgrade wire message.
    InvalidWire(&'static str),
    /// Unsupported upgrade wire protocol version.
    UnsupportedVersion(u16),
    /// A committed sandbox had no prepared handover state from Phase 1 (for example, it was
    /// registered on the active switch after the prepare). Reported per-job in
    /// [`ImportedSwitch::left_out`].
    SandboxMismatch(JobId),
    /// The sandbox was registered again between the prepare and the commit. Reported per-job in
    /// [`ImportedSwitch::left_out`].
    RegistrationSuperseded(JobId),
    /// A prepared sandbox is registered on a home network that is not its job's own.
    HomeNetworkMismatch { job_id: JobId, network_id: u64 },
}

impl fmt::Display for SwitchUpgradeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ShmNic(e) => write!(f, "switch upgrade SHM NIC error: {e}"),
            Self::Ring(e) => write!(f, "switch upgrade ring/fdpass error: {e}"),
            Self::Switch(e) => write!(f, "switch upgrade switch error: {e}"),
            Self::UnauthorizedPeer { peer, expected_uid } => write!(
                f,
                "unauthorized upgrade peer uid={} (pid={}); expected uid={expected_uid}",
                peer.uid, peer.pid
            ),
            Self::AuthFailed => write!(f, "switch upgrade HMAC authentication failed"),
            Self::InvalidWire(msg) => write!(f, "invalid switch upgrade wire payload: {msg}"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported switch upgrade protocol version: {v}")
            }
            Self::SandboxMismatch(id) => write!(
                f,
                "switch upgrade commit sandbox {}-{} missing prepared handover state",
                id.shard, id.sequence
            ),
            Self::RegistrationSuperseded(id) => write!(
                f,
                "switch upgrade commit sandbox {}-{} was registered again after the prepare",
                id.shard, id.sequence
            ),
            Self::HomeNetworkMismatch { job_id, network_id } => write!(
                f,
                "switch upgrade refused: sandbox {}-{} is on home network {network_id}, not its job's own; drain the old worker and restart it",
                job_id.shard, job_id.sequence
            ),
        }
    }
}

impl std::error::Error for SwitchUpgradeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ShmNic(e) => Some(e),
            Self::Ring(e) => Some(e),
            Self::Switch(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ShmNicError> for SwitchUpgradeError {
    fn from(err: ShmNicError) -> Self {
        Self::ShmNic(err)
    }
}

impl From<RingError> for SwitchUpgradeError {
    fn from(err: RingError) -> Self {
        Self::Ring(err)
    }
}

impl From<SwitchError> for SwitchUpgradeError {
    fn from(err: SwitchError) -> Self {
        Self::Switch(err)
    }
}

/// Summary returned by [`Switch::send_upgrade_prepare`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UpgradePrepareSummary {
    pub sandbox_count: usize,
    pub shm_port_count: usize,
    pub location_count: usize,
}

/// Summary returned by [`Switch::commit_upgrade_handover`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UpgradeCommitSummary {
    pub sandbox_count: usize,
    pub shm_port_count: usize,
    pub location_count: usize,
}

// ============================================================================
// Peer Credential Verification (100% Safe Rust via `SO_PEERCRED`)
// ============================================================================

fn verify_peer_cred(
    sock: BorrowedFd<'_>,
    policy: UpgradePeerPolicy,
) -> Result<PeerCred, SwitchUpgradeError> {
    let cred = peer_cred(sock)?;
    match policy {
        UpgradePeerPolicy::SameUid => {
            let (a, _b) = UnixStream::pair().map_err(RingError::Io)?;
            let local = peer_cred(&a)?;
            if cred.uid != local.uid {
                return Err(SwitchUpgradeError::UnauthorizedPeer {
                    peer: cred,
                    expected_uid: local.uid,
                });
            }
        }
        UpgradePeerPolicy::ExactUid(expected_uid) => {
            if cred.uid != expected_uid {
                return Err(SwitchUpgradeError::UnauthorizedPeer {
                    peer: cred,
                    expected_uid,
                });
            }
        }
        UpgradePeerPolicy::AnyPeer => {}
    }
    Ok(cred)
}

// ============================================================================
// Wire Codec (HMAC-SHA256 Authenticated `"RVSU"` v9)
// ============================================================================

struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], SwitchUpgradeError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(SwitchUpgradeError::InvalidWire("wire offset overflow"))?;
        if end > self.buf.len() {
            return Err(SwitchUpgradeError::InvalidWire("truncated wire payload"));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, SwitchUpgradeError> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SwitchUpgradeError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, SwitchUpgradeError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, SwitchUpgradeError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
    }

    fn read_job_id(&mut self) -> Result<JobId, SwitchUpgradeError> {
        let shard = self.read_u16()?;
        let sequence = self.read_u64()?;
        Ok(JobId::new(shard, sequence))
    }

    fn read_ip_addr(&mut self) -> Result<IpAddr, SwitchUpgradeError> {
        match self.read_u8()? {
            4 => {
                let b = self.take(4)?;
                Ok(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])))
            }
            6 => {
                let b: [u8; 16] = self.take(16)?.try_into().unwrap();
                Ok(IpAddr::V6(Ipv6Addr::from(b)))
            }
            _ => Err(SwitchUpgradeError::InvalidWire("invalid IP address family")),
        }
    }

    fn read_socket_addr(&mut self) -> Result<SocketAddr, SwitchUpgradeError> {
        let ip = self.read_ip_addr()?;
        let port = self.read_u16()?;
        Ok(SocketAddr::new(ip, port))
    }

    fn read_bytes(&mut self, max_len: usize) -> Result<Vec<u8>, SwitchUpgradeError> {
        let len = self.read_u32()? as usize;
        if len > max_len {
            return Err(SwitchUpgradeError::InvalidWire(
                "wire byte vector exceeds maximum bound",
            ));
        }
        Ok(self.take(len)?.to_vec())
    }

    fn finish(self) -> Result<(), SwitchUpgradeError> {
        if self.remaining() != 0 {
            return Err(SwitchUpgradeError::InvalidWire(
                "trailing bytes in switch upgrade payload",
            ));
        }
        Ok(())
    }
}

fn write_job_id(out: &mut Vec<u8>, id: JobId) {
    out.extend_from_slice(&id.shard.to_le_bytes());
    out.extend_from_slice(&id.sequence.to_le_bytes());
}

fn write_ip_addr(out: &mut Vec<u8>, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            out.push(4);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.push(6);
            out.extend_from_slice(&v6.octets());
        }
    }
}

fn write_socket_addr(out: &mut Vec<u8>, addr: SocketAddr) {
    write_ip_addr(out, addr.ip());
    out.extend_from_slice(&addr.port().to_le_bytes());
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8], max_len: usize) -> Result<(), SwitchUpgradeError> {
    if bytes.len() > max_len {
        return Err(SwitchUpgradeError::InvalidWire(
            "byte vector exceeds maximum upgrade bound",
        ));
    }
    let len = u32::try_from(bytes.len())
        .map_err(|_| SwitchUpgradeError::InvalidWire("byte vector length overflow"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_rule_action(action: RuleAction) -> u8 {
    match action {
        RuleAction::Deny => 0,
        RuleAction::Allow => 1,
    }
}

fn decode_rule_action(b: u8) -> Result<RuleAction, SwitchUpgradeError> {
    match b {
        0 => Ok(RuleAction::Deny),
        1 => Ok(RuleAction::Allow),
        _ => Err(SwitchUpgradeError::InvalidWire("invalid RuleAction byte")),
    }
}

fn encode_cidr_proto(proto: CidrProto) -> u8 {
    match proto {
        CidrProto::Any => 0,
        CidrProto::Tcp => 1,
        CidrProto::Udp => 2,
        CidrProto::Icmp => 3,
    }
}

fn decode_cidr_proto(b: u8) -> Result<CidrProto, SwitchUpgradeError> {
    match b {
        0 => Ok(CidrProto::Any),
        1 => Ok(CidrProto::Tcp),
        2 => Ok(CidrProto::Udp),
        3 => Ok(CidrProto::Icmp),
        _ => Err(SwitchUpgradeError::InvalidWire("invalid CidrProto byte")),
    }
}

fn write_egress_policy(out: &mut Vec<u8>, policy: &EgressPolicy) -> Result<(), SwitchUpgradeError> {
    if policy.cidr_rules.len() > MAX_POLICY_RULES || policy.domain_rules.len() > MAX_POLICY_RULES {
        return Err(SwitchUpgradeError::InvalidWire(
            "egress policy rule count exceeds upgrade bound",
        ));
    }

    out.push(encode_rule_action(policy.default_action));
    let mut flags = 0u8;
    if policy.allow_http_host_on_port_80 {
        flags |= 1 << 0;
    }
    if policy.block_metadata_and_local {
        flags |= 1 << 1;
    }
    out.push(flags);

    out.extend_from_slice(&(policy.cidr_rules.len() as u32).to_le_bytes());
    for rule in &policy.cidr_rules {
        match rule.cidr {
            IpCidr::V4 { addr, prefix_len } => {
                if prefix_len > 32 {
                    return Err(SwitchUpgradeError::InvalidWire("IPv4 CIDR prefix_len > 32"));
                }
                out.push(4);
                out.extend_from_slice(&addr.octets());
                out.push(prefix_len);
            }
            IpCidr::V6 { addr, prefix_len } => {
                if prefix_len > 128 {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "IPv6 CIDR prefix_len > 128",
                    ));
                }
                out.push(6);
                out.extend_from_slice(&addr.octets());
                out.push(prefix_len);
            }
        }
        out.push(encode_cidr_proto(rule.proto));
        out.push(encode_rule_action(rule.action));
        if rule.ports.lo > rule.ports.hi {
            return Err(SwitchUpgradeError::InvalidWire("CIDR port range lo > hi"));
        }
        out.extend_from_slice(&rule.ports.lo.to_le_bytes());
        out.extend_from_slice(&rule.ports.hi.to_le_bytes());
    }

    out.extend_from_slice(&(policy.domain_rules.len() as u32).to_le_bytes());
    for rule in &policy.domain_rules {
        let (kind, s) = match &rule.pattern {
            DomainPattern::Exact(s) => (0u8, s.as_str()),
            DomainPattern::Wildcard(s) => (1u8, s.as_str()),
        };
        if s.len() > MAX_DOMAIN_LEN {
            return Err(SwitchUpgradeError::InvalidWire(
                "domain pattern exceeds MAX_DOMAIN_LEN",
            ));
        }
        out.push(kind);
        out.push(encode_rule_action(rule.action));
        out.extend_from_slice(&(s.len() as u16).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    Ok(())
}

fn read_egress_policy(r: &mut WireReader<'_>) -> Result<EgressPolicy, SwitchUpgradeError> {
    let default_action = decode_rule_action(r.read_u8()?)?;
    let flags = r.read_u8()?;
    if (flags & !0b11) != 0 {
        return Err(SwitchUpgradeError::InvalidWire(
            "non-zero reserved egress policy flags",
        ));
    }
    let allow_http_host_on_port_80 = (flags & (1 << 0)) != 0;
    let block_metadata_and_local = (flags & (1 << 1)) != 0;

    let cidr_count = r.read_u32()? as usize;
    if cidr_count > MAX_POLICY_RULES {
        return Err(SwitchUpgradeError::InvalidWire(
            "CIDR rule count exceeds upgrade bound",
        ));
    }
    let mut cidr_rules = Vec::with_capacity(cidr_count);
    for _ in 0..cidr_count {
        let cidr = match r.read_u8()? {
            4 => {
                let b = r.take(4)?;
                let prefix_len = r.read_u8()?;
                if prefix_len > 32 {
                    return Err(SwitchUpgradeError::InvalidWire("IPv4 CIDR prefix_len > 32"));
                }
                IpCidr::v4(Ipv4Addr::new(b[0], b[1], b[2], b[3]), prefix_len)
            }
            6 => {
                let b: [u8; 16] = r.take(16)?.try_into().unwrap();
                let prefix_len = r.read_u8()?;
                if prefix_len > 128 {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "IPv6 CIDR prefix_len > 128",
                    ));
                }
                IpCidr::v6(Ipv6Addr::from(b), prefix_len)
            }
            _ => return Err(SwitchUpgradeError::InvalidWire("invalid CIDR IP family")),
        };
        let proto = decode_cidr_proto(r.read_u8()?)?;
        let action = decode_rule_action(r.read_u8()?)?;
        let lo = r.read_u16()?;
        let hi = r.read_u16()?;
        if lo > hi {
            return Err(SwitchUpgradeError::InvalidWire("CIDR port range lo > hi"));
        }
        cidr_rules.push(CidrRule {
            cidr,
            proto,
            action,
            ports: PortRange { lo, hi },
        });
    }

    let domain_count = r.read_u32()? as usize;
    if domain_count > MAX_POLICY_RULES {
        return Err(SwitchUpgradeError::InvalidWire(
            "domain rule count exceeds upgrade bound",
        ));
    }
    let mut domain_rules = Vec::with_capacity(domain_count);
    for _ in 0..domain_count {
        let kind = r.read_u8()?;
        let action = decode_rule_action(r.read_u8()?)?;
        let len = r.read_u16()? as usize;
        if len > MAX_DOMAIN_LEN {
            return Err(SwitchUpgradeError::InvalidWire(
                "domain pattern length exceeds MAX_DOMAIN_LEN",
            ));
        }
        let raw = r.take(len)?;
        let s = std::str::from_utf8(raw)
            .map_err(|_| SwitchUpgradeError::InvalidWire("invalid UTF-8 domain pattern"))?
            .to_owned();
        let pattern = match kind {
            0 => DomainPattern::Exact(s),
            1 => DomainPattern::Wildcard(s),
            _ => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "invalid DomainPattern discriminant",
                ));
            }
        };
        domain_rules.push(DomainRule { pattern, action });
    }

    Ok(EgressPolicy {
        default_action,
        cidr_rules,
        domain_rules,
        allow_http_host_on_port_80,
        block_metadata_and_local,
    })
}

/// Losslessly encode an [`EgressPolicy`] into the switch-upgrade wire format.
pub fn encode_egress_policy(policy: &EgressPolicy) -> Result<Vec<u8>, SwitchUpgradeError> {
    let mut out = Vec::new();
    write_egress_policy(&mut out, policy)?;
    Ok(out)
}

/// Decode an [`EgressPolicy`] from the switch-upgrade wire format.
pub fn decode_egress_policy(buf: &[u8]) -> Result<EgressPolicy, SwitchUpgradeError> {
    let mut r = WireReader::new(buf);
    let policy = read_egress_policy(&mut r)?;
    r.finish()?;
    Ok(policy)
}

fn write_mesh_set(out: &mut Vec<u8>, meshes: MeshSet) {
    let slice = meshes.as_slice();
    out.push(slice.len() as u8);
    for &id in slice {
        out.extend_from_slice(&id.to_le_bytes());
    }
}

fn read_mesh_set(r: &mut WireReader<'_>) -> Result<MeshSet, SwitchUpgradeError> {
    let count = r.read_u8()? as usize;
    if count > MAX_MESH_MEMBERSHIPS {
        return Err(SwitchUpgradeError::InvalidWire(
            "mesh_ids count exceeds MAX_MESH_MEMBERSHIPS",
        ));
    }
    let mut buf = [0u64; MAX_MESH_MEMBERSHIPS];
    for slot in &mut buf[..count] {
        *slot = r.read_u64()?;
    }
    MeshSet::new(&buf[..count]).map_err(|e| match e {
        MeshSetError::TooMany { .. } => {
            SwitchUpgradeError::InvalidWire("mesh_ids count exceeds MAX_MESH_MEMBERSHIPS")
        }
        MeshSetError::Duplicate(_) => {
            SwitchUpgradeError::InvalidWire("duplicate mesh id in mesh_ids")
        }
        MeshSetError::MissingMeshBit(_) => {
            SwitchUpgradeError::InvalidWire("mesh id missing MESH_ID_BIT")
        }
    })
}

fn write_mesh_names(
    out: &mut Vec<u8>,
    mesh_ids: MeshSet,
    mesh_names: &MeshNames,
) -> Result<(), SwitchUpgradeError> {
    let count = mesh_ids.len();
    debug_assert!(count <= MAX_MESH_MEMBERSHIPS);
    for idx in 0..count {
        match mesh_names.get(idx) {
            None => out.push(0),
            Some(name) => {
                let bytes = name.as_bytes();
                if bytes.is_empty() || bytes.len() > MAX_DNS_LABEL_LEN {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "mesh name length exceeds MAX_DNS_LABEL_LEN",
                    ));
                }
                out.push(1);
                out.push(bytes.len() as u8);
                out.extend_from_slice(bytes);
            }
        }
    }
    Ok(())
}

fn read_mesh_names(
    r: &mut WireReader<'_>,
    mesh_ids: MeshSet,
) -> Result<MeshNames, SwitchUpgradeError> {
    let count = mesh_ids.len();
    let mut raw_names = Vec::with_capacity(count);
    for _ in 0..count {
        match r.read_u8()? {
            0 => raw_names.push(None),
            1 => {
                let len = r.read_u8()? as usize;
                if len == 0 || len > MAX_DNS_LABEL_LEN {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "mesh name length out of bounds",
                    ));
                }
                let raw = r.take(len)?;
                let s = std::str::from_utf8(raw)
                    .map_err(|_| SwitchUpgradeError::InvalidWire("invalid UTF-8 mesh name"))?;
                raw_names.push(Some(s.to_owned()));
            }
            _ => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "invalid mesh name presence tag",
                ));
            }
        }
    }
    let validated =
        MeshNames::validate_for(mesh_ids, &raw_names).map_err(SwitchUpgradeError::InvalidWire)?;
    for (idx, raw) in raw_names.iter().enumerate() {
        if let Some(raw_str) = raw
            && validated.get(idx) != Some(raw_str.as_str())
        {
            return Err(SwitchUpgradeError::InvalidWire(
                "mesh name is not in canonical lowercase form",
            ));
        }
    }
    Ok(validated)
}

fn write_location_entries(
    out: &mut Vec<u8>,
    entries: &[(LocationEntry, u64)],
) -> Result<(), SwitchUpgradeError> {
    if entries.len() > MAX_UPGRADE_LOCATIONS {
        return Err(SwitchUpgradeError::InvalidWire(
            "location entry count exceeds upgrade bound",
        ));
    }
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for &(entry, remaining_ttl_ms) in entries {
        write_job_id(out, entry.job_id);
        out.extend_from_slice(&entry.worker_id.to_le_bytes());
        write_socket_addr(out, entry.worker_addr);
        out.extend_from_slice(&entry.region_id.to_le_bytes());
        out.extend_from_slice(&entry.epoch.0.to_le_bytes());
        out.extend_from_slice(&entry.tenant_id.to_le_bytes());
        out.extend_from_slice(&entry.environment_id.to_le_bytes());
        out.extend_from_slice(&entry.network_id.to_le_bytes());
        write_mesh_set(out, entry.mesh_ids);
        out.extend_from_slice(&remaining_ttl_ms.to_le_bytes());
    }
    Ok(())
}

fn read_location_entries(
    r: &mut WireReader<'_>,
) -> Result<Vec<(LocationEntry, u64)>, SwitchUpgradeError> {
    let count = r.read_u32()? as usize;
    if count > MAX_UPGRADE_LOCATIONS {
        return Err(SwitchUpgradeError::InvalidWire(
            "location entry count exceeds upgrade bound",
        ));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let job_id = r.read_job_id()?;
        let worker_id: WorkerId = r.read_u64()?;
        let worker_addr = r.read_socket_addr()?;
        let region_id = r.read_u16()?;
        let epoch = PlacementEpoch(r.read_u64()?);
        let tenant_id: TenantId = r.read_u64()?;
        let environment_id = r.read_u32()?;
        let network_id = r.read_u64()?;
        if (network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchUpgradeError::InvalidWire(
                "location entry network_id has MESH_ID_BIT set",
            ));
        }
        let mesh_ids = read_mesh_set(r)?;
        let remaining_ttl_ms = r.read_u64()?;
        out.push((
            LocationEntry {
                job_id,
                worker_id,
                worker_addr,
                region_id,
                epoch,
                tenant_id,
                environment_id,
                network_id,
                mesh_ids,
            },
            remaining_ttl_ms,
        ));
    }
    Ok(out)
}

fn seal_envelope(msg_type: u8, body: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, SwitchUpgradeError> {
    let total = ENVELOPE_HEADER_LEN + body.len() + HMAC_TAG_LEN;
    if total > MAX_UPGRADE_PAYLOAD_BYTES {
        return Err(SwitchUpgradeError::InvalidWire(
            "switch upgrade message exceeds MAX_UPGRADE_PAYLOAD_BYTES",
        ));
    }
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    out.extend_from_slice(&SWITCH_UPGRADE_VERSION.to_le_bytes());
    out.push(msg_type);
    out.push(0u8); // reserved
    out.extend_from_slice(body);

    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&hmac_key, &out);
    out.extend_from_slice(tag.as_ref());
    Ok(out)
}

fn open_envelope<'a>(
    wire: &'a [u8],
    expected_msg_type: u8,
    key: &[u8; 32],
) -> Result<&'a [u8], SwitchUpgradeError> {
    if wire.len() < ENVELOPE_HEADER_LEN + HMAC_TAG_LEN {
        return Err(SwitchUpgradeError::InvalidWire(
            "switch upgrade envelope too short",
        ));
    }
    if wire[0..4] != SWITCH_UPGRADE_MAGIC {
        return Err(SwitchUpgradeError::InvalidWire(
            "invalid switch upgrade magic",
        ));
    }
    let version = u16::from_le_bytes([wire[4], wire[5]]);
    if version != SWITCH_UPGRADE_VERSION {
        return Err(SwitchUpgradeError::UnsupportedVersion(version));
    }
    if wire[6] != expected_msg_type {
        return Err(SwitchUpgradeError::InvalidWire(
            "unexpected switch upgrade message type",
        ));
    }
    if wire[7] != 0 {
        return Err(SwitchUpgradeError::InvalidWire(
            "non-zero reserved byte in switch upgrade header",
        ));
    }

    let split = wire.len() - HMAC_TAG_LEN;
    let (signed, tag) = wire.split_at(split);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::verify(&hmac_key, signed, tag).map_err(|_| SwitchUpgradeError::AuthFailed)?;

    Ok(&signed[ENVELOPE_HEADER_LEN..])
}

// ============================================================================
// Decoded Phase 1 / Phase 2 Manifests
// ============================================================================

struct PreparedSandboxMeta {
    job_id: JobId,
    registration_gen: u64,
    tenant_id: TenantId,
    network_id: u64,
    epoch: PlacementEpoch,
    egress_blocks: Vec<EgressBlock>,
    dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    egress_policy: EgressPolicy,
    rate_limits: RateLimits,
    has_shm_nic: bool,
}

struct DecodedPrepare {
    has_tunnel_socket: bool,
    sandboxes: Vec<PreparedSandboxMeta>,
    location_entries: Vec<(LocationEntry, u64)>,
}

struct PreparedSandbox {
    meta: PreparedSandboxMeta,
    standby_port: Option<StandbySwitchShmNicPort>,
}

struct CommitDeltaEntry {
    job_id: JobId,
    registration_gen: u64,
    environment_id: u32,
    mesh_ids: MeshSet,
    mesh_names: MeshNames,
    remaining_lease_ms: u64,
    sealed_state_token: Vec<u8>,
    shm_cursors: Option<(u64, u64)>,
}

struct SandboxImport {
    meta: PreparedSandboxMeta,
    port: StandbySwitchShmNicPort,
    cursors: (u64, u64),
    state: ImportedSandboxState,
    remaining_lease_ms: u64,
    environment_id: u32,
    mesh_ids: MeshSet,
    mesh_names: MeshNames,
}

impl SandboxImport {
    fn activate(
        self,
        switch: &Switch,
        lease_anchor: u64,
        activating: &mut ActivatingPorts,
    ) -> Result<(), SwitchUpgradeError> {
        let (next_seq, drained_up_to) = self.cursors;
        let port = Arc::new(self.port.commit(Some(next_seq), Some(drained_up_to))?);
        activating.0.push(Arc::clone(&port));
        let meta = self.meta;
        let registered = switch.register_sandbox(SandboxRegistration {
            job_id: meta.job_id,
            tenant_id: meta.tenant_id,
            network_id: meta.network_id,
            epoch: meta.epoch,
            lease_deadline_ms: lease_anchor.saturating_add(self.remaining_lease_ms),
            egress_blocks: meta.egress_blocks,
            dedicated_ingress_ips: meta.dedicated_ingress_ips,
            egress_policy: meta.egress_policy,
            rate_limits: meta.rate_limits,
            nic: port,
            imported_state: Some(self.state),
        });
        if let Err(error) = registered {
            let port = activating.0.pop().unwrap();
            let _ = port.detach_for_handover();
            return Err(error.into());
        }
        switch.set_imported_mesh_memberships(
            meta.job_id,
            self.environment_id,
            self.mesh_ids,
            self.mesh_names,
        );
        Ok(())
    }
}

enum CommitCandidate {
    Ready(Box<SandboxImport>),
    LeftOut(LeftOutJob),
}

// Hold a reference even when registration consumes the NIC and then fails.
#[derive(Default)]
struct ActivatingPorts(Vec<Arc<SharedMemNicPort>>);

impl Drop for ActivatingPorts {
    fn drop(&mut self) {
        for port in &self.0 {
            let _ = port.detach_for_handover();
        }
    }
}

struct DecodedCommit {
    sandboxes: Vec<CommitDeltaEntry>,
    location_entries: Vec<(LocationEntry, u64)>,
}

// ============================================================================
// Active Switch Side (Phase 1 Prepare + Phase 2 Commit)
// ============================================================================

impl Switch {
    /// **Phase 1 (active switch live):** Snapshot all registered sandboxes, their sealed
    /// policy/DNS state, and fresh location cache entries, authenticate them with HMAC-SHA256
    /// using `config.policy_token_key`, and transfer them plus cloned read-only `SharedMemNicPort`
    /// descriptors (`SCM_RIGHTS`) to a standby switch over `sock`.
    ///
    /// The active switch remains live and continues forwarding frames throughout Phase 1.
    /// If the standby aborts or drops, shared memory is completely untouched.
    pub fn send_upgrade_prepare(
        &self,
        sock: impl AsFd,
    ) -> Result<UpgradePrepareSummary, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let snap = self.snapshot_for_upgrade();
        if snap.sandboxes.len() > MAX_UPGRADE_SANDBOXES {
            return Err(SwitchUpgradeError::InvalidWire(
                "sandbox count exceeds upgrade bound",
            ));
        }

        let tunnel_fd = self.tunnel_handover_socket();
        let mut body = Vec::new();
        body.push(u8::from(tunnel_fd.is_some()));
        body.extend_from_slice(&(snap.sandboxes.len() as u32).to_le_bytes());

        let mut shm_port_count = 0usize;
        for sb in &snap.sandboxes {
            if sb.egress_blocks.len() > MAX_EGRESS_BLOCKS_PER_SANDBOX {
                return Err(SwitchUpgradeError::InvalidWire(
                    "egress_blocks count exceeds upgrade bound",
                ));
            }
            if sb.dedicated_ingress_ips.len() > MAX_DEDICATED_IPS_PER_SANDBOX {
                return Err(SwitchUpgradeError::InvalidWire(
                    "dedicated_ingress_ips count exceeds upgrade bound",
                ));
            }

            write_job_id(&mut body, sb.job_id);
            body.extend_from_slice(&sb.registration_gen.to_le_bytes());
            body.extend_from_slice(&sb.tenant_id.to_le_bytes());
            body.extend_from_slice(&sb.environment_id.to_le_bytes());
            body.extend_from_slice(&sb.network_id.to_le_bytes());
            write_mesh_set(&mut body, sb.mesh_ids);
            write_mesh_names(&mut body, sb.mesh_ids, &sb.mesh_names)?;
            body.extend_from_slice(&sb.epoch.0.to_le_bytes());
            body.extend_from_slice(&sb.remaining_lease_ms.to_le_bytes());

            body.extend_from_slice(&(sb.egress_blocks.len() as u32).to_le_bytes());
            for blk in &sb.egress_blocks {
                body.extend_from_slice(&blk.region_id.to_le_bytes());
                body.extend_from_slice(&blk.public_ipv4.octets());
                body.extend_from_slice(&blk.port_base.to_le_bytes());
                body.extend_from_slice(&blk.port_len.to_le_bytes());
            }

            body.extend_from_slice(&(sb.dedicated_ingress_ips.len() as u32).to_le_bytes());
            for dip in &sb.dedicated_ingress_ips {
                body.extend_from_slice(&dip.region_id.to_le_bytes());
                write_ip_addr(&mut body, dip.ip);
            }

            write_egress_policy(&mut body, &sb.egress_policy)?;

            body.extend_from_slice(&sb.rate_limits.bytes_per_sec.to_le_bytes());
            body.extend_from_slice(&sb.rate_limits.burst_bytes.to_le_bytes());
            body.extend_from_slice(&sb.rate_limits.packets_per_sec.to_le_bytes());
            body.extend_from_slice(&sb.rate_limits.burst_packets.to_le_bytes());

            write_bytes(&mut body, &sb.sealed_state_token, MAX_STATE_TOKEN_LEN)?;

            let has_shm = sb.shm_nic.is_some();
            if has_shm {
                shm_port_count += 1;
            }
            body.push(u8::from(has_shm));
        }

        write_location_entries(&mut body, &snap.location_entries)?;

        let envelope = seal_envelope(MSG_PHASE1_PREPARE, &body, self.policy_token_key())?;
        send_all_fds(sock, &envelope, tunnel_fd.as_slice())?;

        for sb in &snap.sandboxes {
            if let Some(port) = sb.shm_nic.as_deref()
                && let Some(shm) = port.as_shm_nic()
            {
                shm.send_handover_to_standby(sock)?;
            }
        }

        Ok(UpgradePrepareSummary {
            sandbox_count: snap.sandboxes.len(),
            shm_port_count,
            location_count: snap.location_entries.len(),
        })
    }

    /// **Phase 2 (active switch stopped):** Quiesce and retire this switch, flushing any pending
    /// GRO buckets, exporting each sandbox's final HMAC-sealed policy/DNS state, detaching every
    /// [`SharedMemNicPort`] WITHOUT setting `STATE_CLOSED` on any shared ring, clearing this
    /// switch's sandbox table, and sending the HMAC-authenticated commit delta over `sock`.
    ///
    /// Callers MUST call [`Switch::stop`] and join the [`Switch::run`] thread before invoking
    /// this method so no concurrent forwarding races with ring detachment.
    pub fn commit_upgrade_handover(
        &self,
        sock: impl AsFd,
    ) -> Result<UpgradeCommitSummary, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let snap = self.retire_for_upgrade_commit()?;
        if snap.sandboxes.len() > MAX_UPGRADE_SANDBOXES {
            return Err(SwitchUpgradeError::InvalidWire(
                "commit sandbox count exceeds upgrade bound",
            ));
        }

        let mut body = Vec::new();
        body.extend_from_slice(&(snap.sandboxes.len() as u32).to_le_bytes());

        let mut shm_port_count = 0usize;
        for sb in &snap.sandboxes {
            write_job_id(&mut body, sb.job_id);
            body.extend_from_slice(&sb.registration_gen.to_le_bytes());
            body.extend_from_slice(&sb.environment_id.to_le_bytes());
            write_mesh_set(&mut body, sb.mesh_ids);
            write_mesh_names(&mut body, sb.mesh_ids, &sb.mesh_names)?;
            body.extend_from_slice(&sb.remaining_lease_ms.to_le_bytes());
            write_bytes(&mut body, &sb.sealed_state_token, MAX_STATE_TOKEN_LEN)?;
            match sb.shm_cursors {
                Some((next_seq, drained_up_to)) => {
                    shm_port_count += 1;
                    body.push(1);
                    body.extend_from_slice(&next_seq.to_le_bytes());
                    body.extend_from_slice(&drained_up_to.to_le_bytes());
                }
                None => {
                    body.push(0);
                }
            }
        }

        write_location_entries(&mut body, &snap.location_entries)?;

        let envelope = seal_envelope(MSG_PHASE2_COMMIT, &body, self.policy_token_key())?;
        send_all_fds(sock, &envelope, &[])?;

        Ok(UpgradeCommitSummary {
            sandbox_count: snap.sandboxes.len(),
            shm_port_count,
            location_count: snap.location_entries.len(),
        })
    }
}

// ============================================================================
// Standby Switch Side (Phase 1 Receive + Abort / Phase 2 Commit)
// ============================================================================

/// The live switch and the jobs left out of the import.
pub struct ImportedSwitch {
    pub switch: Switch,
    pub left_out: Vec<LeftOutJob>,
}

/// A committed job omitted from the live switch, with its rings left open.
///
/// Includes jobs whose NIC activation or registration failed, jobs registered on the active
/// switch after the prepare ([`SwitchUpgradeError::SandboxMismatch`]), and jobs registered
/// again after the prepare ([`SwitchUpgradeError::RegistrationSuperseded`]).
#[derive(Debug)]
pub struct LeftOutJob {
    pub job_id: JobId,
    pub error: SwitchUpgradeError,
}

/// A sample of the standby clock taken before the active switch snapshots the commit.
pub struct ImportAnchor(u64);

/// Read-only standby switch prepared to take over all live sandboxes from a running [`Switch`].
///
/// Dropping a [`StandbySwitch`] or calling [`StandbySwitch::abort`] before
/// [`StandbySwitch::commit_from_peer`] releases all cloned descriptors with **ZERO shared-memory
/// writes** and leaves the active switch and every running warden completely untouched.
pub struct StandbySwitch {
    config: SwitchConfig,
    transport: Arc<dyn TunnelTransport>,
    locations: Arc<dyn LocationLookup>,
    aliases: Arc<dyn AliasDirectory>,
    upstream_dns: Arc<dyn UpstreamResolver>,
    clock: Arc<dyn MonotonicClock>,
    egress_sink: Option<Arc<dyn EgressSink>>,
    peer_policy: UpgradePeerPolicy,
    peer_cred: PeerCred,
    sandboxes: Vec<PreparedSandbox>,
    location_entries: Vec<(LocationEntry, u64)>,
}

impl StandbySwitch {
    /// **Phase 1 (standby receiver):** Authenticate the peer via `SO_PEERCRED`
    /// ([`UpgradePeerPolicy::SameUid`]), verify and parse the Phase 1 prepare bundle, and attach
    /// every [`StandbySwitchShmNicPort`] in read-only mode.
    #[allow(clippy::too_many_arguments)]
    pub fn recv_upgrade_prepare(
        config: SwitchConfig,
        transport: Arc<dyn TunnelTransport>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::recv_upgrade_prepare_with_policy(
            config,
            transport,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            UpgradePeerPolicy::SameUid,
            sock,
            spin_iters,
        )
    }

    /// Same as [`Self::recv_upgrade_prepare`] with an explicit [`UpgradePeerPolicy`].
    #[allow(clippy::too_many_arguments)]
    pub fn recv_upgrade_prepare_with_policy(
        config: SwitchConfig,
        transport: Arc<dyn TunnelTransport>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        peer_policy: UpgradePeerPolicy,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::recv_upgrade_prepare_inner(
            config,
            Some(transport),
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            peer_policy,
            sock,
            spin_iters,
        )
    }

    /// **Phase 1 (standby receiver, inheriting the active switch's tunnel socket):** Same as
    /// [`Self::recv_upgrade_prepare`], except the standby builds its [`UdpTunnelTransport`] from
    /// the UDP socket descriptor carried with the prepare message rather than taking a
    /// caller-supplied transport.
    ///
    /// Between prepare and commit only the active switch reads the shared tunnel socket; the
    /// standby holds the descriptor without polling or reading it until [`Self::commit_from_peer`]
    /// constructs the live [`Switch`] after the active switch has stopped reading.
    #[allow(clippy::too_many_arguments)]
    pub fn recv_upgrade_prepare_inheriting_tunnel(
        config: SwitchConfig,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        Self::recv_upgrade_prepare_inner(
            config,
            None,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            UpgradePeerPolicy::SameUid,
            sock,
            spin_iters,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn recv_upgrade_prepare_inner(
        config: SwitchConfig,
        supplied_transport: Option<Arc<dyn TunnelTransport>>,
        locations: Arc<dyn LocationLookup>,
        aliases: Arc<dyn AliasDirectory>,
        upstream_dns: Arc<dyn UpstreamResolver>,
        clock: Arc<dyn MonotonicClock>,
        egress_sink: Option<Arc<dyn EgressSink>>,
        peer_policy: UpgradePeerPolicy,
        sock: impl AsFd,
        spin_iters: u32,
    ) -> Result<Self, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let cred = verify_peer_cred(sock, peer_policy)?;

        let (wire, fds) = recv_all_fds(sock, MAX_UPGRADE_PAYLOAD_BYTES, 1)?;
        let mut fds = fds.into_iter();
        let tunnel_fd = fds.next();
        if fds.next().is_some() {
            return Err(SwitchUpgradeError::InvalidWire(
                "unexpected file descriptors on Phase 1 prepare manifest",
            ));
        }

        let body = open_envelope(&wire, MSG_PHASE1_PREPARE, &config.policy_token_key)?;
        let decoded = decode_prepare_body(body, &config.policy_token_key)?;

        match (decoded.has_tunnel_socket, tunnel_fd.is_some()) {
            (true, false) => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "prepare manifest sets tunnel socket flag without a file descriptor",
                ));
            }
            (false, true) => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "unexpected file descriptor on prepare manifest without tunnel socket flag",
                ));
            }
            _ => {}
        }

        let transport: Arc<dyn TunnelTransport> = match (supplied_transport, tunnel_fd) {
            (Some(transport), fd) => {
                drop(fd);
                transport
            }
            (None, Some(fd)) => {
                let inherited = UdpTunnelTransport::from_socket(UdpSocket::from(fd))
                    .map_err(|e| SwitchUpgradeError::Switch(SwitchError::Tunnel(e)))?;
                Arc::new(inherited)
            }
            (None, None) => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "prepare manifest did not carry a tunnel socket to inherit",
                ));
            }
        };

        config.validate_tunnel_addr(transport.local_addr())?;

        let mut sandboxes = Vec::with_capacity(decoded.sandboxes.len());
        for meta in decoded.sandboxes {
            let standby_port = if meta.has_shm_nic {
                Some(SharedMemNicPort::attach_standby_from_peer(
                    sock, spin_iters,
                )?)
            } else {
                None
            };
            sandboxes.push(PreparedSandbox { meta, standby_port });
        }

        Ok(Self {
            config,
            transport,
            locations,
            aliases,
            upstream_dns,
            clock,
            egress_sink,
            peer_policy,
            peer_cred: cred,
            sandboxes,
            location_entries: decoded.location_entries,
        })
    }

    /// Number of sandboxes prepared for takeover.
    pub fn sandbox_count(&self) -> usize {
        self.sandboxes.len()
    }

    /// Home network ID recorded for each sandbox in the prepare bundle.
    pub fn prepared_home_networks(&self) -> impl Iterator<Item = (JobId, u64)> + '_ {
        self.sandboxes
            .iter()
            .map(|sandbox| (sandbox.meta.job_id, sandbox.meta.network_id))
    }

    /// Number of [`StandbySwitchShmNicPort`]s attached in read-only standby mode.
    pub fn shm_port_count(&self) -> usize {
        self.sandboxes
            .iter()
            .filter(|s| s.standby_port.is_some())
            .count()
    }

    /// Number of cached location entries prepared for takeover.
    pub fn location_count(&self) -> usize {
        self.location_entries.len()
    }

    /// Kernel-authenticated peer credentials observed on the upgrade socket.
    pub const fn peer_cred(&self) -> PeerCred {
        self.peer_cred
    }

    /// Abort the prepared upgrade and release all standby mappings with **ZERO shared-memory
    /// writes**, leaving the active switch completely untouched.
    pub fn abort(self) {
        drop(self);
    }

    /// Sample this standby's clock before telling the active switch to commit. The sample
    /// precedes the sender's snapshot, so imported lease, allowance, and location-cache
    /// deadlines fall at or before their deadlines on the sender, to the clocks' millisecond
    /// precision.
    pub fn import_anchor(&self) -> ImportAnchor {
        ImportAnchor(self.clock.now_ms())
    }

    /// Authenticate the commit and validate every retained job's final token before activating
    /// any port. A malformed commit (including duplicate job IDs or mismatched NIC shape) or an
    /// invalid final token fails the whole import with every ring left open.
    ///
    /// Otherwise, import each prepared job independently. A job registered after the prepare
    /// ([`SwitchUpgradeError::SandboxMismatch`]), registered again after the prepare
    /// ([`SwitchUpgradeError::RegistrationSuperseded`]), or failing port activation is left out
    /// on its own with its error in [`ImportedSwitch::left_out`] (in commit order) and its rings
    /// left open. Even if every job is left out, return `Ok` with the live switch and each
    /// omitted job's error.
    ///
    /// Pass this standby's [`Self::import_anchor`] taken before telling the active switch
    /// to commit. Using that pre-snapshot sample for every lease, allowance, and
    /// location-cache entry makes each imported deadline equal to or earlier than the
    /// sender's, to millisecond precision. Process-relative clocks can round on different
    /// millisecond boundaries.
    pub fn commit_from_peer(
        self,
        sock: impl AsFd,
        anchor: ImportAnchor,
    ) -> Result<ImportedSwitch, SwitchUpgradeError> {
        let sock = sock.as_fd();
        let _ = verify_peer_cred(sock, self.peer_policy)?;

        let (wire, extra_fds) = recv_all_fds(sock, MAX_UPGRADE_PAYLOAD_BYTES, 0)?;
        if !extra_fds.is_empty() {
            return Err(SwitchUpgradeError::InvalidWire(
                "unexpected file descriptors on Phase 2 commit delta",
            ));
        }

        let body = open_envelope(&wire, MSG_PHASE2_COMMIT, &self.config.policy_token_key)?;
        let mut commit = decode_commit_body(body)?;

        let mut prepared_by_id: HashMap<JobId, PreparedSandbox> = self
            .sandboxes
            .into_iter()
            .map(|sb| (sb.meta.job_id, sb))
            .collect();

        // Validate every retained job's final token before constructing the switch or activating
        // any port. Jobs added or re-registered after the prepare are recorded as per-job
        // omissions in commit order.
        let mut candidates = Vec::with_capacity(commit.sandboxes.len());
        for delta in commit.sandboxes {
            let Some(prepared) = prepared_by_id.remove(&delta.job_id) else {
                candidates.push(CommitCandidate::LeftOut(LeftOutJob {
                    job_id: delta.job_id,
                    error: SwitchUpgradeError::SandboxMismatch(delta.job_id),
                }));
                continue;
            };
            // The prepared NIC and metadata belong to one registration only.
            if prepared.meta.registration_gen != delta.registration_gen {
                drop(prepared);
                candidates.push(CommitCandidate::LeftOut(LeftOutJob {
                    job_id: delta.job_id,
                    error: SwitchUpgradeError::RegistrationSuperseded(delta.job_id),
                }));
                continue;
            }
            let (port, cursors) = match (prepared.standby_port, delta.shm_cursors) {
                (Some(port), Some(cursors)) => (port, cursors),
                (None, None) => {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "non-SHM NicPort cannot be committed across switch self-upgrade",
                    ));
                }
                _ => {
                    return Err(SwitchUpgradeError::InvalidWire(
                        "commit NIC shape does not match prepared sandbox",
                    ));
                }
            };
            let meta = prepared.meta;
            let state = ImportedSandboxState::WorkerHeld(
                meta.egress_policy
                    .unseal_state(
                        &delta.sealed_state_token,
                        meta.job_id,
                        meta.network_id,
                        &self.config.policy_token_key,
                        anchor.0,
                    )
                    .map_err(SwitchError::InvalidStateToken)?,
            );
            candidates.push(CommitCandidate::Ready(Box::new(SandboxImport {
                meta,
                port,
                cursors,
                state,
                remaining_lease_ms: delta.remaining_lease_ms,
                environment_id: delta.environment_id,
                // decode_commit_body already validated the IDs and aligned names.
                mesh_ids: delta.mesh_ids,
                mesh_names: delta.mesh_names,
            })));
        }

        let switch = Switch::new(
            self.config,
            self.transport,
            self.locations,
            self.aliases,
            self.upstream_dns,
            self.clock,
            self.egress_sink,
        )?;

        let mut activating = ActivatingPorts::default();
        let mut left_out = Vec::new();
        for candidate in candidates {
            match candidate {
                CommitCandidate::Ready(import) => {
                    let job_id = import.meta.job_id;
                    if let Err(error) = import.activate(&switch, anchor.0, &mut activating) {
                        left_out.push(LeftOutJob { job_id, error });
                    }
                }
                CommitCandidate::LeftOut(job) => left_out.push(job),
            }
        }
        if !left_out.is_empty() && !commit.location_entries.is_empty() {
            // A fresh cache entry may predate a local registration of the same job.
            let omitted: HashSet<_> = left_out.iter().map(|job| job.job_id).collect();
            commit
                .location_entries
                .retain(|(entry, _)| !omitted.contains(&entry.job_id));
        }
        switch.install_upgraded_location_entries(&commit.location_entries, anchor.0);
        activating.0.clear();
        Ok(ImportedSwitch { switch, left_out })
    }
}

fn decode_prepare_body(
    body: &[u8],
    policy_token_key: &[u8; 32],
) -> Result<DecodedPrepare, SwitchUpgradeError> {
    let mut r = WireReader::new(body);
    let has_tunnel_socket = match r.read_u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(SwitchUpgradeError::InvalidWire(
                "invalid has_tunnel_socket boolean byte",
            ));
        }
    };
    let count = r.read_u32()? as usize;
    if count > MAX_UPGRADE_SANDBOXES {
        return Err(SwitchUpgradeError::InvalidWire(
            "prepare sandbox count exceeds upgrade bound",
        ));
    }
    let mut sandboxes = Vec::with_capacity(count);
    let mut seen_ids = HashSet::with_capacity(count);
    for _ in 0..count {
        let job_id = r.read_job_id()?;
        if !seen_ids.insert(job_id) {
            return Err(SwitchUpgradeError::InvalidWire(
                "duplicate sandbox id in prepare",
            ));
        }
        let registration_gen = r.read_u64()?;
        let tenant_id = r.read_u64()?;
        let _environment_id = r.read_u32()?;
        let network_id = r.read_u64()?;
        if (network_id & MESH_ID_BIT) != 0 {
            return Err(SwitchUpgradeError::InvalidWire(
                "home network_id has MESH_ID_BIT set",
            ));
        }
        let mesh_ids = read_mesh_set(&mut r)?;
        let _mesh_names = read_mesh_names(&mut r, mesh_ids)?;
        let epoch = PlacementEpoch(r.read_u64()?);
        let _remaining_lease_ms = r.read_u64()?;

        let blk_count = r.read_u32()? as usize;
        if blk_count > MAX_EGRESS_BLOCKS_PER_SANDBOX {
            return Err(SwitchUpgradeError::InvalidWire(
                "egress_blocks count exceeds upgrade bound",
            ));
        }
        let mut egress_blocks = Vec::with_capacity(blk_count);
        for _ in 0..blk_count {
            let region_id = r.read_u16()?;
            let octets = r.take(4)?;
            let public_ipv4 = Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3]);
            let port_base = r.read_u16()?;
            let port_len = r.read_u16()?;
            egress_blocks.push(EgressBlock {
                region_id,
                public_ipv4,
                port_base,
                port_len,
            });
        }

        let dip_count = r.read_u32()? as usize;
        if dip_count > MAX_DEDICATED_IPS_PER_SANDBOX {
            return Err(SwitchUpgradeError::InvalidWire(
                "dedicated_ingress_ips count exceeds upgrade bound",
            ));
        }
        let mut dedicated_ingress_ips = Vec::with_capacity(dip_count);
        for _ in 0..dip_count {
            let region_id = r.read_u16()?;
            let ip = r.read_ip_addr()?;
            dedicated_ingress_ips.push(DedicatedIngressIp { region_id, ip });
        }

        let egress_policy = read_egress_policy(&mut r)?;

        let rate_limits = RateLimits {
            bytes_per_sec: r.read_u64()?,
            burst_bytes: r.read_u64()?,
            packets_per_sec: r.read_u64()?,
            burst_packets: r.read_u64()?,
        };

        let sealed_state_token = r.read_bytes(MAX_STATE_TOKEN_LEN)?;
        // Prepare validates and discards this state. Only the final token supplies deadlines.
        egress_policy
            .unseal_state(&sealed_state_token, job_id, network_id, policy_token_key, 0)
            .map_err(SwitchError::InvalidStateToken)?;

        let has_shm_nic = match r.read_u8()? {
            0 => false,
            1 => true,
            _ => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "invalid has_shm_nic boolean byte",
                ));
            }
        };

        sandboxes.push(PreparedSandboxMeta {
            job_id,
            registration_gen,
            tenant_id,
            network_id,
            epoch,
            egress_blocks,
            dedicated_ingress_ips,
            egress_policy,
            rate_limits,
            has_shm_nic,
        });
    }

    let location_entries = read_location_entries(&mut r)?;
    r.finish()?;
    Ok(DecodedPrepare {
        has_tunnel_socket,
        sandboxes,
        location_entries,
    })
}

fn decode_commit_body(body: &[u8]) -> Result<DecodedCommit, SwitchUpgradeError> {
    let mut r = WireReader::new(body);
    let count = r.read_u32()? as usize;
    if count > MAX_UPGRADE_SANDBOXES {
        return Err(SwitchUpgradeError::InvalidWire(
            "commit sandbox count exceeds upgrade bound",
        ));
    }
    let mut sandboxes = Vec::with_capacity(count);
    let mut seen_ids = HashSet::with_capacity(count);
    for _ in 0..count {
        let job_id = r.read_job_id()?;
        if !seen_ids.insert(job_id) {
            return Err(SwitchUpgradeError::InvalidWire(
                "duplicate sandbox id in commit",
            ));
        }
        let registration_gen = r.read_u64()?;
        let environment_id = r.read_u32()?;
        let mesh_ids = read_mesh_set(&mut r)?;
        let mesh_names = read_mesh_names(&mut r, mesh_ids)?;
        let remaining_lease_ms = r.read_u64()?;
        let sealed_state_token = r.read_bytes(MAX_STATE_TOKEN_LEN)?;
        let shm_cursors = match r.read_u8()? {
            0 => None,
            1 => {
                let next_seq = r.read_u64()?;
                let drained_up_to = r.read_u64()?;
                Some((next_seq, drained_up_to))
            }
            _ => {
                return Err(SwitchUpgradeError::InvalidWire(
                    "invalid shm_cursors tag byte",
                ));
            }
        };
        sandboxes.push(CommitDeltaEntry {
            job_id,
            registration_gen,
            environment_id,
            mesh_ids,
            mesh_names,
            remaining_lease_ms,
            sealed_state_token,
            shm_cursors,
        });
    }
    let location_entries = read_location_entries(&mut r)?;
    r.finish()?;
    Ok(DecodedCommit {
        sandboxes,
        location_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_set_wire_roundtrip_and_malformed_rejection() {
        let m1 = MESH_ID_BIT | 11;
        let m2 = MESH_ID_BIT | 22;
        let set = MeshSet::new(&[m2, m1]).unwrap();

        let mut buf = Vec::new();
        write_mesh_set(&mut buf, set);
        assert_eq!(buf.len(), 1 + 2 * 8);
        assert_eq!(buf[0], 2);

        let mut r = WireReader::new(&buf);
        let decoded = read_mesh_set(&mut r).unwrap();
        r.finish().unwrap();
        assert_eq!(decoded, set);

        // Empty round-trip
        let mut empty_buf = Vec::new();
        write_mesh_set(&mut empty_buf, MeshSet::EMPTY);
        assert_eq!(empty_buf, vec![0]);
        let mut r_empty = WireReader::new(&empty_buf);
        assert_eq!(read_mesh_set(&mut r_empty).unwrap(), MeshSet::EMPTY);
        r_empty.finish().unwrap();

        // Count above bound (5) rejected.
        let mut too_many = vec![5u8];
        for i in 0..5u64 {
            too_many.extend_from_slice(&(MESH_ID_BIT | i).to_le_bytes());
        }
        let mut r_many = WireReader::new(&too_many);
        assert!(matches!(
            read_mesh_set(&mut r_many),
            Err(SwitchUpgradeError::InvalidWire(_))
        ));

        // Duplicate rejected.
        let mut dup = vec![2u8];
        dup.extend_from_slice(&m1.to_le_bytes());
        dup.extend_from_slice(&m1.to_le_bytes());
        let mut r_dup = WireReader::new(&dup);
        assert!(matches!(
            read_mesh_set(&mut r_dup),
            Err(SwitchUpgradeError::InvalidWire(_))
        ));

        // ID without MESH_ID_BIT rejected.
        let mut no_bit = vec![1u8];
        no_bit.extend_from_slice(&42u64.to_le_bytes());
        let mut r_no_bit = WireReader::new(&no_bit);
        assert!(matches!(
            read_mesh_set(&mut r_no_bit),
            Err(SwitchUpgradeError::InvalidWire(_))
        ));

        // Truncated rejected.
        let mut r_trunc = WireReader::new(&buf[..buf.len() - 1]);
        assert!(matches!(
            read_mesh_set(&mut r_trunc),
            Err(SwitchUpgradeError::InvalidWire(_))
        ));
    }

    #[test]
    fn open_envelope_rejects_version_2() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&2u16.to_le_bytes());
        wire.push(MSG_PHASE1_PREPARE);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(2)));
    }

    #[test]
    fn open_envelope_rejects_version_3() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&3u16.to_le_bytes());
        wire.push(MSG_PHASE1_PREPARE);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(3)));
    }

    #[test]
    fn open_envelope_rejects_version_4() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&4u16.to_le_bytes());
        wire.push(MSG_PHASE1_PREPARE);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(4)));
    }

    #[test]
    fn open_envelope_rejects_version_5() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&5u16.to_le_bytes());
        wire.push(MSG_PHASE1_PREPARE);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(5)));
    }

    #[test]
    fn open_envelope_rejects_version_6() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&6u16.to_le_bytes());
        wire.push(MSG_PHASE1_PREPARE);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(6)));
    }

    #[test]
    fn open_envelope_rejects_version_8() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&8u16.to_le_bytes());
        wire.push(MSG_PHASE1_PREPARE);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(8)));
    }

    #[test]
    fn open_envelope_rejects_version_9() {
        let key = [0x44; 32];
        let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
        wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
        wire.extend_from_slice(&9u16.to_le_bytes());
        wire.push(MSG_PHASE2_COMMIT);
        wire.push(0);
        let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let tag = hmac::sign(&hmac_key, &wire);
        wire.extend_from_slice(tag.as_ref());

        let err = open_envelope(&wire, MSG_PHASE2_COMMIT, &key).unwrap_err();
        assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(9)));
    }

    #[test]
    fn mesh_names_wire_roundtrip_and_malformed_rejection() {
        let m1 = MESH_ID_BIT | 11;
        let m2 = MESH_ID_BIT | 22;
        let set = MeshSet::new(&[m1, m2]).unwrap();
        let names = MeshNames::validate_for(set, &[Some("backend".into()), None]).unwrap();

        let mut buf = Vec::new();
        write_mesh_names(&mut buf, set, &names).unwrap();
        // No count byte: slot 0 = (tag=1, len=7, "backend"), slot 1 = (tag=0).
        assert_eq!(buf, b"\x01\x07backend\x00");
        let mut r = WireReader::new(&buf);
        let decoded = read_mesh_names(&mut r, set).unwrap();
        r.finish().unwrap();
        assert_eq!(decoded, names);

        // Empty round-trip: 0 mesh ids -> 0 bytes written and read.
        let mut empty_buf = Vec::new();
        write_mesh_names(&mut empty_buf, MeshSet::EMPTY, &MeshNames::EMPTY).unwrap();
        assert!(empty_buf.is_empty());
        let mut r_empty = WireReader::new(&empty_buf);
        assert_eq!(
            read_mesh_names(&mut r_empty, MeshSet::EMPTY).unwrap(),
            MeshNames::EMPTY
        );
        r_empty.finish().unwrap();

        // Too few entries (only 1 entry for 2 mesh ids) is a truncated record.
        let mut r_short = WireReader::new(&[0u8]);
        assert!(matches!(
            read_mesh_names(&mut r_short, set),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("truncated")
        ));

        // Trailing bytes after the last entry are caught by WireReader::finish.
        let mut r_trailing = WireReader::new(&[0u8, 0u8, 0u8]);
        assert_eq!(
            read_mesh_names(&mut r_trailing, set).unwrap(),
            MeshNames::EMPTY
        );
        assert!(matches!(
            r_trailing.finish(),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("trailing bytes")
        ));

        // Non-canonical (uppercase) wire name rejected.
        for non_canon in [b"Alpha".as_slice(), b"BACKEND", b"backEnd-1"] {
            let mut raw = vec![1u8, non_canon.len() as u8];
            raw.extend_from_slice(non_canon);
            raw.push(0u8);
            let mut r_upper = WireReader::new(&raw);
            assert!(
                matches!(
                    read_mesh_names(&mut r_upper, set),
                    Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("canonical")
                ),
                "expected canonical InvalidWire for {non_canon:?}"
            );
        }

        // Invalid presence tag rejected.
        let mut r_tag = WireReader::new(&[2u8, 0u8]);
        assert!(matches!(
            read_mesh_names(&mut r_tag, set),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("presence tag")
        ));

        // Empty name (tag=1, len=0) rejected.
        let mut r_empty_name = WireReader::new(&[1u8, 0u8, 0u8]);
        assert!(matches!(
            read_mesh_names(&mut r_empty_name, set),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("out of bounds")
        ));

        // 64-byte name rejected.
        let mut over63 = vec![1u8, 64u8];
        over63.extend_from_slice(&[b'a'; 64]);
        over63.push(0u8);
        let mut r_over63 = WireReader::new(&over63);
        assert!(matches!(
            read_mesh_names(&mut r_over63, set),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("out of bounds")
        ));

        // Bad label (leading hyphen, dot, non-ASCII) rejected.
        for bad in [b"-bad".as_slice(), b"a.b", "caf\u{00e9}".as_bytes()] {
            let mut raw = vec![1u8, bad.len() as u8];
            raw.extend_from_slice(bad);
            raw.push(0u8);
            let mut r_bad = WireReader::new(&raw);
            assert!(
                matches!(
                    read_mesh_names(&mut r_bad, set),
                    Err(SwitchUpgradeError::InvalidWire(_))
                ),
                "expected InvalidWire for bad wire name {bad:?}"
            );
        }

        // Duplicate name rejected.
        let mut dup = vec![1u8, 4u8];
        dup.extend_from_slice(b"same");
        dup.push(1u8);
        dup.push(4u8);
        dup.extend_from_slice(b"same");
        let mut r_dup = WireReader::new(&dup);
        assert!(matches!(
            read_mesh_names(&mut r_dup, set),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("duplicate")
        ));

        // Truncated mid-record rejected.
        let mut r_trunc = WireReader::new(&buf[..buf.len() - 1]);
        assert!(matches!(
            read_mesh_names(&mut r_trunc, set),
            Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("truncated")
        ));
    }

    #[test]
    fn decode_prepare_body_validates_tunnel_socket_flag() {
        let key = [0x44; 32];
        for (flag, expected) in [(0u8, false), (1u8, true)] {
            let mut body = vec![flag];
            body.extend_from_slice(&0u32.to_le_bytes()); // sandbox_count
            body.extend_from_slice(&0u32.to_le_bytes()); // location_count
            let decoded = decode_prepare_body(&body, &key).unwrap();
            assert_eq!(decoded.has_tunnel_socket, expected);
            assert!(decoded.sandboxes.is_empty());
            assert!(decoded.location_entries.is_empty());
        }

        for bad_flag in [2u8, 0x7f, 0xff] {
            let mut body = vec![bad_flag];
            body.extend_from_slice(&0u32.to_le_bytes());
            body.extend_from_slice(&0u32.to_le_bytes());
            let err = decode_prepare_body(&body, &key)
                .err()
                .expect("invalid tunnel socket flag must fail");
            assert!(
                matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("has_tunnel_socket")),
                "expected InvalidWire for flag={bad_flag}, got {err:?}"
            );
        }
    }

    #[test]
    fn location_entries_wire_roundtrip_preserves_mesh_ids() {
        let meshes = MeshSet::new(&[MESH_ID_BIT | 5, MESH_ID_BIT | 9]).unwrap();
        let entry = LocationEntry {
            job_id: JobId::new(3, 77),
            worker_id: 12,
            worker_addr: "127.0.0.1:45000".parse().unwrap(),
            region_id: 2,
            epoch: PlacementEpoch(4),
            tenant_id: 42,
            environment_id: 17,
            network_id: 55,
            mesh_ids: meshes,
        };
        let mut buf = Vec::new();
        write_location_entries(&mut buf, &[(entry, 9_500)]).unwrap();
        let mut r = WireReader::new(&buf);
        let decoded = read_location_entries(&mut r).unwrap();
        r.finish().unwrap();
        assert_eq!(decoded, vec![(entry, 9_500)]);

        // LocationEntry with MESH_ID_BIT set on its home network_id must be rejected.
        let mut bad_entry = entry;
        bad_entry.network_id = MESH_ID_BIT | 55;
        let mut bad_buf = Vec::new();
        write_location_entries(&mut bad_buf, &[(bad_entry, 9_500)]).unwrap();
        let mut r_bad = WireReader::new(&bad_buf);
        assert!(matches!(
            read_location_entries(&mut r_bad),
            Err(SwitchUpgradeError::InvalidWire(_))
        ));
    }

    #[test]
    fn decode_prepare_body_rejects_duplicate_sandbox_id() {
        use crate::policy::{ExportedSandboxState, seal_sandbox_state};

        let key = [0x44; 32];
        let job_id = JobId::new(1, 7);
        let policy = EgressPolicy::deny_all();
        let token = seal_sandbox_state(
            &ExportedSandboxState {
                job_id,
                tenant_id: 7,
                network_id: 55,
                policy_digest: policy.digest(),
                learned_allowances: Vec::new(),
                flow_verdicts: Vec::new(),
            },
            &key,
            0,
        );

        let mut body = vec![0u8]; // has_tunnel_socket = false
        body.extend_from_slice(&2u32.to_le_bytes()); // sandbox_count = 2
        for registration_gen in [1u64, 2u64] {
            write_job_id(&mut body, job_id);
            body.extend_from_slice(&registration_gen.to_le_bytes());
            body.extend_from_slice(&7u64.to_le_bytes()); // tenant_id
            body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
            body.extend_from_slice(&55u64.to_le_bytes()); // network_id
            write_mesh_set(&mut body, MeshSet::EMPTY);
            write_mesh_names(&mut body, MeshSet::EMPTY, &MeshNames::EMPTY).unwrap();
            body.extend_from_slice(&1u64.to_le_bytes()); // epoch
            body.extend_from_slice(&10_000u64.to_le_bytes()); // remaining_lease_ms
            body.extend_from_slice(&0u32.to_le_bytes()); // egress_blocks
            body.extend_from_slice(&0u32.to_le_bytes()); // dedicated_ingress_ips
            write_egress_policy(&mut body, &policy).unwrap();
            for _ in 0..4 {
                body.extend_from_slice(&0u64.to_le_bytes()); // rate_limits
            }
            write_bytes(&mut body, &token, MAX_STATE_TOKEN_LEN).unwrap();
            body.push(1u8); // has_shm_nic
        }
        body.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0

        let err = decode_prepare_body(&body, &key)
            .err()
            .expect("duplicate job_id in prepare must fail");
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("duplicate")),
            "expected duplicate InvalidWire, got {err:?}"
        );
    }

    #[test]
    fn decode_commit_body_rejects_duplicate_sandbox_id() {
        let job_id = JobId::new(1, 7);
        let mut body = Vec::new();
        body.extend_from_slice(&2u32.to_le_bytes()); // sandbox_count = 2
        for registration_gen in [1u64, 2u64] {
            write_job_id(&mut body, job_id);
            body.extend_from_slice(&registration_gen.to_le_bytes());
            body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
            write_mesh_set(&mut body, MeshSet::EMPTY);
            write_mesh_names(&mut body, MeshSet::EMPTY, &MeshNames::EMPTY).unwrap();
            body.extend_from_slice(&10_000u64.to_le_bytes()); // remaining_lease_ms
            write_bytes(&mut body, &[], MAX_STATE_TOKEN_LEN).unwrap();
            body.push(1u8); // has shm_cursors
            body.extend_from_slice(&1u64.to_le_bytes()); // next_seq
            body.extend_from_slice(&0u64.to_le_bytes()); // drained_up_to
        }
        body.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0

        let err = decode_commit_body(&body)
            .err()
            .expect("duplicate job_id in commit must fail");
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("duplicate")),
            "expected duplicate InvalidWire, got {err:?}"
        );
    }
}
