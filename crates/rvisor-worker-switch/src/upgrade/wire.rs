//! Wire codec (HMAC-SHA256 authenticated `"RVSU"` v10) and Phase 1 / Phase 2
//! manifest encoders and decoders for switch live self-upgrade.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use ring::hmac;
use rvisor_protocol::{JobId, PlacementEpoch, ProjectId, WorkerId};

use crate::location::{
    LocationEntry, MAX_DNS_LABEL_LEN, MAX_MESH_MEMBERSHIPS, MESH_ID_BIT, MeshNames, MeshSet,
    MeshSetError,
};
use crate::policy::{
    CidrProto, CidrRule, DedicatedIngressIp, DomainPattern, DomainRule, EgressBlock, EgressPolicy,
    IpCidr, PortRange, RuleAction,
};
use crate::ratelimit::RateLimits;
use crate::switch::SwitchError;

use super::{SWITCH_UPGRADE_MAGIC, SWITCH_UPGRADE_VERSION, SwitchUpgradeError};

pub(super) const MSG_PHASE1_PREPARE: u8 = 1;
pub(super) const MSG_PHASE2_COMMIT: u8 = 2;

pub(super) const ENVELOPE_HEADER_LEN: usize = 8;
pub(super) const HMAC_TAG_LEN: usize = 32;

pub(super) const MAX_UPGRADE_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_UPGRADE_SANDBOXES: usize = 65_536;
pub(super) const MAX_UPGRADE_LOCATIONS: usize = 262_144;
pub(super) const MAX_EGRESS_BLOCKS_PER_SANDBOX: usize = 1024;
pub(super) const MAX_DEDICATED_IPS_PER_SANDBOX: usize = 1024;
const MAX_POLICY_RULES: usize = 4096;
const MAX_DOMAIN_LEN: usize = 512;
pub(super) const MAX_STATE_TOKEN_LEN: usize = 4 * 1024 * 1024;

// ============================================================================
// Wire Codec (HMAC-SHA256 Authenticated `"RVSU"` v10)
// ============================================================================

pub(super) struct WireReader<'a> {
    inner: rvisor_common::bin::BinReader<'a>,
}

impl<'a> WireReader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self {
            inner: rvisor_common::bin::BinReader::new(buf),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], SwitchUpgradeError> {
        self.inner
            .get_slice(n)
            .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))
    }

    fn read_u8(&mut self) -> Result<u8, SwitchUpgradeError> {
        self.inner
            .get_u8()
            .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))
    }

    fn read_u16(&mut self) -> Result<u16, SwitchUpgradeError> {
        self.inner
            .get_u16()
            .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))
    }

    fn read_u32(&mut self) -> Result<u32, SwitchUpgradeError> {
        self.inner
            .get_u32()
            .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))
    }

    fn read_u64(&mut self) -> Result<u64, SwitchUpgradeError> {
        self.inner
            .get_u64()
            .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))
    }

    fn read_job_id(&mut self) -> Result<JobId, SwitchUpgradeError> {
        let shard = self.read_u16()?;
        let sequence = self.read_u64()?;
        Ok(JobId::new(shard, sequence))
    }

    fn read_ip_addr(&mut self) -> Result<IpAddr, SwitchUpgradeError> {
        match self.read_u8()? {
            4 => {
                let b = self
                    .inner
                    .get_exact::<4>()
                    .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))?;
                Ok(IpAddr::V4(Ipv4Addr::from(b)))
            }
            6 => {
                let b = self
                    .inner
                    .get_exact::<16>()
                    .map_err(|_| SwitchUpgradeError::InvalidWire("truncated wire payload"))?;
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
        self.inner
            .get_len_prefixed_u32(max_len)
            .map(<[u8]>::to_vec)
            .map_err(|e| match e {
                rvisor_common::bin::BinError::LengthExceeded { .. } => {
                    SwitchUpgradeError::InvalidWire("wire byte vector exceeds maximum bound")
                }
                _ => SwitchUpgradeError::InvalidWire("truncated wire payload"),
            })
    }

    pub(super) fn finish(self) -> Result<(), SwitchUpgradeError> {
        self.inner.finish_exact().map_err(|_| {
            SwitchUpgradeError::InvalidWire("trailing bytes in switch upgrade payload")
        })
    }
}

pub(super) fn write_job_id(out: &mut Vec<u8>, id: JobId) {
    out.extend_from_slice(&id.shard.to_le_bytes());
    out.extend_from_slice(&id.sequence.to_le_bytes());
}

pub(super) fn write_ip_addr(out: &mut Vec<u8>, ip: IpAddr) {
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

pub(super) fn write_bytes(
    out: &mut Vec<u8>,
    bytes: &[u8],
    max_len: usize,
) -> Result<(), SwitchUpgradeError> {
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

pub(super) fn write_egress_policy(
    out: &mut Vec<u8>,
    policy: &EgressPolicy,
) -> Result<(), SwitchUpgradeError> {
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

pub(super) fn write_mesh_set(out: &mut Vec<u8>, meshes: MeshSet) {
    let slice = meshes.as_slice();
    out.push(slice.len() as u8);
    for &id in slice {
        out.extend_from_slice(&id.to_le_bytes());
    }
}

pub(super) fn read_mesh_set(r: &mut WireReader<'_>) -> Result<MeshSet, SwitchUpgradeError> {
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

pub(super) fn write_mesh_names(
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

pub(super) fn read_mesh_names(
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

pub(super) fn write_location_entries(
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

pub(super) fn read_location_entries(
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
        let tenant_id: ProjectId = r.read_u64()?;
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

pub(super) fn seal_envelope(
    msg_type: u8,
    body: &[u8],
    key: &[u8; 32],
) -> Result<Vec<u8>, SwitchUpgradeError> {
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

pub(super) fn open_envelope<'a>(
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

pub(super) struct PreparedSandboxMeta {
    pub(super) job_id: JobId,
    pub(super) registration_gen: u64,
    pub(super) tenant_id: ProjectId,
    pub(super) network_id: u64,
    pub(super) epoch: PlacementEpoch,
    pub(super) egress_blocks: Vec<EgressBlock>,
    pub(super) dedicated_ingress_ips: Vec<DedicatedIngressIp>,
    pub(super) egress_policy: EgressPolicy,
    pub(super) rate_limits: RateLimits,
    pub(super) has_shm_nic: bool,
}

pub(super) struct DecodedPrepare {
    pub(super) has_tunnel_socket: bool,
    pub(super) sandboxes: Vec<PreparedSandboxMeta>,
    pub(super) location_entries: Vec<(LocationEntry, u64)>,
}

pub(super) struct CommitDeltaEntry {
    pub(super) job_id: JobId,
    pub(super) registration_gen: u64,
    pub(super) environment_id: u32,
    pub(super) mesh_ids: MeshSet,
    pub(super) mesh_names: MeshNames,
    pub(super) remaining_lease_ms: u64,
    pub(super) sealed_state_token: Vec<u8>,
    pub(super) shm_cursors: Option<(u64, u64)>,
}

pub(super) struct DecodedCommit {
    pub(super) sandboxes: Vec<CommitDeltaEntry>,
    pub(super) location_entries: Vec<(LocationEntry, u64)>,
}

pub(super) fn decode_prepare_body(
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

pub(super) fn decode_commit_body(body: &[u8]) -> Result<DecodedCommit, SwitchUpgradeError> {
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
