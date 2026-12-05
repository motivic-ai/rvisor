//! Exportable and HMAC-SHA256 authenticated sandbox policy state tokens.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_protocol::{JobId, ProjectId};

use crate::crypto::{SHA256_LEN, hmac_sha256, verify_hmac_sha256};

use super::engine::{ExportedFlowVerdict, ExportedVerdict, FlowKey, LearnedAllowance};

/// Magic bytes for HMAC-authenticated sealed policy state tokens (`"RVST"`).
pub const STATE_TOKEN_MAGIC: [u8; 4] = *b"RVST";

/// Current state token wire version.
pub const STATE_TOKEN_VERSION: u16 = 3;

/// Switch-learned per-sandbox state exported across switch restarts or sandbox moves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportedSandboxState {
    pub job_id: JobId,
    pub tenant_id: ProjectId,
    pub network_id: u64,
    pub policy_digest: [u8; SHA256_LEN],
    pub learned_allowances: Vec<LearnedAllowance>,
    pub flow_verdicts: Vec<ExportedFlowVerdict>,
}

/// Errors returned when unsealing an HMAC-authenticated sandbox policy state token.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StateTokenError {
    TooShort,
    InvalidMagic,
    UnsupportedVersion(u16),
    InvalidMac,
    MalformedBody,
    IdentityMismatch,
    PolicyMismatch,
}

impl core::fmt::Display for StateTokenError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooShort => write!(f, "policy state token too short"),
            Self::InvalidMagic => write!(f, "invalid policy state token magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported state token version {v}"),
            Self::InvalidMac => write!(f, "policy state token HMAC verification failed"),
            Self::MalformedBody => write!(f, "malformed policy state token body"),
            Self::IdentityMismatch => {
                write!(
                    f,
                    "policy state token bound to a different sandbox or network"
                )
            }
            Self::PolicyMismatch => write!(f, "policy state token bound to a different policy"),
        }
    }
}

impl std::error::Error for StateTokenError {}

/// Serialize and authenticate [`ExportedSandboxState`] with an HMAC-SHA256 tag
/// keyed by a switch/cluster secret that wardens never possess. Each learned allowance
/// carries its remaining validity at `now_ms` on the sealing switch.
pub fn seal_sandbox_state(
    state: &ExportedSandboxState,
    cluster_secret: &[u8; 32],
    now_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&STATE_TOKEN_MAGIC);
    out.extend_from_slice(&STATE_TOKEN_VERSION.to_le_bytes());
    out.extend_from_slice(&state.job_id.to_le_bytes());
    out.extend_from_slice(&state.tenant_id.to_le_bytes());
    out.extend_from_slice(&state.network_id.to_le_bytes());
    out.extend_from_slice(&state.policy_digest);

    out.extend_from_slice(&(state.learned_allowances.len() as u32).to_le_bytes());
    for a in &state.learned_allowances {
        encode_ip(&mut out, a.dst_ip);
        out.extend_from_slice(&(a.domain.len() as u16).to_le_bytes());
        out.extend_from_slice(a.domain.as_bytes());
        out.extend_from_slice(&a.expires_at_ms.saturating_sub(now_ms).to_le_bytes());
    }

    out.extend_from_slice(&(state.flow_verdicts.len() as u32).to_le_bytes());
    for fv in &state.flow_verdicts {
        encode_ip(&mut out, fv.flow.src_ip);
        encode_ip(&mut out, fv.flow.dst_ip);
        out.extend_from_slice(&fv.flow.src_port.to_le_bytes());
        out.extend_from_slice(&fv.flow.dst_port.to_le_bytes());
        match &fv.verdict {
            ExportedVerdict::Allowed { domain } => {
                out.push(1);
                out.extend_from_slice(&(domain.len() as u16).to_le_bytes());
                out.extend_from_slice(domain.as_bytes());
            }
            ExportedVerdict::Denied => {
                out.push(0);
            }
        }
    }

    let mac = hmac_sha256(cluster_secret, &out);
    out.extend_from_slice(&mac);
    out
}

/// Verify the HMAC-SHA256 tag and identity/policy bindings of an opaque state token,
/// returning the authenticated [`ExportedSandboxState`] with allowance expiries relative
/// to `anchor_ms` on the receiving switch.
pub fn unseal_sandbox_state(
    token: &[u8],
    expected_job_id: JobId,
    expected_network_id: u64,
    expected_policy_digest: &[u8; SHA256_LEN],
    cluster_secret: &[u8; 32],
    anchor_ms: u64,
) -> Result<ExportedSandboxState, StateTokenError> {
    let min_len = 4 + 2 + 10 + 8 + 8 + 32 + 4 + 4 + SHA256_LEN;
    if token.len() < min_len {
        return Err(StateTokenError::TooShort);
    }

    let body_len = token.len() - SHA256_LEN;
    let body = &token[..body_len];
    let mac: [u8; SHA256_LEN] = token[body_len..].try_into().unwrap();
    if !verify_hmac_sha256(cluster_secret, body, &mac) {
        return Err(StateTokenError::InvalidMac);
    }

    if body[0..4] != STATE_TOKEN_MAGIC {
        return Err(StateTokenError::InvalidMagic);
    }
    let version = u16::from_le_bytes([body[4], body[5]]);
    if version != STATE_TOKEN_VERSION {
        return Err(StateTokenError::UnsupportedVersion(version));
    }

    let mut cur = 6usize;
    let job_id = JobId::from_le_bytes(read_exact::<10>(body, &mut cur)?);
    let tenant_id = u64::from_le_bytes(read_exact::<8>(body, &mut cur)?);
    let network_id = u64::from_le_bytes(read_exact::<8>(body, &mut cur)?);
    let policy_digest = read_exact::<32>(body, &mut cur)?;

    if job_id != expected_job_id || network_id != expected_network_id {
        return Err(StateTokenError::IdentityMismatch);
    }
    if &policy_digest != expected_policy_digest {
        return Err(StateTokenError::PolicyMismatch);
    }

    let allowance_count = u32::from_le_bytes(read_exact::<4>(body, &mut cur)?) as usize;
    let mut learned_allowances = Vec::with_capacity(allowance_count.min(4096));
    for _ in 0..allowance_count {
        let dst_ip = decode_ip(body, &mut cur)?;
        let dom_len = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?) as usize;
        let dom_bytes = read_slice(body, &mut cur, dom_len)?;
        let domain = core::str::from_utf8(dom_bytes)
            .map_err(|_| StateTokenError::MalformedBody)?
            .to_owned();
        let remaining_ms = u64::from_le_bytes(read_exact::<8>(body, &mut cur)?);
        if remaining_ms == 0 {
            continue;
        }
        learned_allowances.push(LearnedAllowance {
            dst_ip,
            domain,
            expires_at_ms: anchor_ms.saturating_add(remaining_ms),
        });
    }

    let verdict_count = u32::from_le_bytes(read_exact::<4>(body, &mut cur)?) as usize;
    let mut flow_verdicts = Vec::with_capacity(verdict_count.min(4096));
    for _ in 0..verdict_count {
        let src_ip = decode_ip(body, &mut cur)?;
        let dst_ip = decode_ip(body, &mut cur)?;
        let src_port = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?);
        let dst_port = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?);
        let tag = read_exact::<1>(body, &mut cur)?[0];
        let verdict = match tag {
            0 => ExportedVerdict::Denied,
            1 => {
                let dom_len = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?) as usize;
                let dom_bytes = read_slice(body, &mut cur, dom_len)?;
                let domain = core::str::from_utf8(dom_bytes)
                    .map_err(|_| StateTokenError::MalformedBody)?
                    .to_owned();
                ExportedVerdict::Allowed { domain }
            }
            _ => return Err(StateTokenError::MalformedBody),
        };
        flow_verdicts.push(ExportedFlowVerdict {
            flow: FlowKey {
                src_ip,
                dst_ip,
                src_port,
                dst_port,
            },
            verdict,
        });
    }

    if cur != body.len() {
        return Err(StateTokenError::MalformedBody);
    }

    Ok(ExportedSandboxState {
        job_id,
        tenant_id,
        network_id,
        policy_digest,
        learned_allowances,
        flow_verdicts,
    })
}

fn encode_ip(out: &mut Vec<u8>, ip: IpAddr) {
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

fn decode_ip(buf: &[u8], cur: &mut usize) -> Result<IpAddr, StateTokenError> {
    let family = read_exact::<1>(buf, cur)?[0];
    match family {
        4 => Ok(IpAddr::V4(Ipv4Addr::from(read_exact::<4>(buf, cur)?))),
        6 => Ok(IpAddr::V6(Ipv6Addr::from(read_exact::<16>(buf, cur)?))),
        _ => Err(StateTokenError::MalformedBody),
    }
}

fn read_exact<const N: usize>(buf: &[u8], cur: &mut usize) -> Result<[u8; N], StateTokenError> {
    if buf.len().saturating_sub(*cur) < N {
        return Err(StateTokenError::MalformedBody);
    }
    let arr: [u8; N] = buf[*cur..*cur + N].try_into().unwrap();
    *cur += N;
    Ok(arr)
}

fn read_slice<'a>(buf: &'a [u8], cur: &mut usize, len: usize) -> Result<&'a [u8], StateTokenError> {
    if buf.len().saturating_sub(*cur) < len {
        return Err(StateTokenError::MalformedBody);
    }
    let s = &buf[*cur..*cur + len];
    *cur += len;
    Ok(s)
}
