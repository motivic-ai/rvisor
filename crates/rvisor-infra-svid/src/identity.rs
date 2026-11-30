//! Canonical SPIFFE workload identities (`SvidId`), typed roles (`SvidRole`),
//! and per-link peer authorization policies (`PeerPolicy` / `AllowedPeers`).

use std::collections::HashSet;
use std::fmt;

/// Errors returned when parsing SPIFFE identities, verifying certificates,
/// or configuring mTLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvidError {
    /// A SPIFFE URI, trust domain, or workload path is malformed.
    InvalidSpiffeUri(String),
    /// A workload path does not match any canonical rvisor role format.
    InvalidRolePath(String),
    /// X.509 DER encoding or decoding failed.
    X509(String),
    /// Cryptographic key generation, signing, or signature verification failed.
    Crypto(String),
    /// Certificate chain or trust bundle validation failed.
    TrustVerification(String),
    /// Peer identity did not satisfy the configured [`PeerPolicy`].
    UnauthorizedPeer {
        /// The authenticated peer SPIFFE URI.
        peer: String,
        /// Reason the policy rejected the peer.
        reason: String,
    },
    /// TLS configuration error.
    TlsConfig(String),
}

impl fmt::Display for SvidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpiffeUri(msg) => write!(f, "invalid SPIFFE URI: {msg}"),
            Self::InvalidRolePath(msg) => write!(f, "invalid SPIFFE role path: {msg}"),
            Self::X509(msg) => write!(f, "X.509 error: {msg}"),
            Self::Crypto(msg) => write!(f, "cryptographic error: {msg}"),
            Self::TrustVerification(msg) => write!(f, "trust verification failed: {msg}"),
            Self::UnauthorizedPeer { peer, reason } => {
                write!(f, "unauthorized peer {peer}: {reason}")
            }
            Self::TlsConfig(msg) => write!(f, "TLS configuration error: {msg}"),
        }
    }
}

impl std::error::Error for SvidError {}

/// SPIFFE-style workload identity parsed from an X.509-SVID URI SAN.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SvidId {
    /// Trust domain (for example, a deployment or cluster identifier).
    pub trust_domain: String,
    /// Workload path inside the trust domain (for example, `region/us-west/worker/<id>`).
    pub path: String,
}

impl SvidId {
    /// Constructs a new `SvidId` from its trust domain and workload path.
    pub fn new(trust_domain: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            trust_domain: trust_domain.into(),
            path: path.into(),
        }
    }

    /// Constructs a canonical `SvidId` from a trust domain and typed [`SvidRole`].
    pub fn from_role(trust_domain: impl Into<String>, role: &SvidRole) -> Result<Self, SvidError> {
        let trust_domain = trust_domain.into();
        validate_trust_domain(&trust_domain)?;
        role.validate()?;
        Ok(Self {
            trust_domain,
            path: role.to_path(),
        })
    }

    /// Formats the identity as a `spiffe://<trust_domain>/<path>` URI.
    pub fn to_spiffe_uri(&self) -> String {
        let trimmed = self.path.trim_start_matches('/');
        format!("spiffe://{}/{}", self.trust_domain, trimmed)
    }

    /// Parses a `spiffe://<trust_domain>/<path>` URI according to the SPIFFE ID specification.
    ///
    /// Rejects missing scheme, empty or malformed trust domains, query/fragment components,
    /// empty segments, `.` or `..` segments, and trailing slashes.
    pub fn parse_spiffe_uri(uri: &str) -> Result<Self, SvidError> {
        let rest = uri
            .strip_prefix("spiffe://")
            .ok_or_else(|| SvidError::InvalidSpiffeUri("missing spiffe:// scheme".into()))?;
        if rest.contains('?') || rest.contains('#') {
            return Err(SvidError::InvalidSpiffeUri(
                "query and fragment components are forbidden".into(),
            ));
        }
        let (trust_domain, path) = rest
            .split_once('/')
            .ok_or_else(|| SvidError::InvalidSpiffeUri("missing workload path".into()))?;
        validate_trust_domain(trust_domain)?;
        validate_path(path)?;
        Ok(Self {
            trust_domain: trust_domain.to_owned(),
            path: path.to_owned(),
        })
    }

    /// Returns the normalized workload path without any leading slash.
    pub fn normalized_path(&self) -> &str {
        self.path.trim_start_matches('/')
    }

    /// Parses this identity's workload path into a canonical [`SvidRole`].
    pub fn role(&self) -> Result<SvidRole, SvidError> {
        SvidRole::parse_path(self.normalized_path())
    }
}

impl fmt::Display for SvidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_spiffe_uri())
    }
}

/// Coarse role category for authorization policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SvidRoleKind {
    Worker,
    Switch,
    Edge,
    Api,
    Scheduler,
    Log,
    Membership,
    Autoscaler,
}

/// Canonical rvisor workload role encoded in a SPIFFE ID path under `spiffe://<trust_domain>/...`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SvidRole {
    /// `region/<r>/worker/<id>`
    Worker { region: String, id: String },
    /// `region/<r>/switch/<id>`
    Switch { region: String, id: String },
    /// `region/<r>/edge/<id>`
    Edge { region: String, id: String },
    /// `region/<r>/api/<id>`
    Api { region: String, id: String },
    /// `region/<r>/scheduler/<id>`
    Scheduler { region: String, id: String },
    /// `region/<r>/log/<shard>/<node>`
    Log {
        region: String,
        shard: String,
        node: String,
    },
    /// `region/<r>/membership/<node>`
    Membership { region: String, node: String },
    /// `region/<r>/autoscaler/<id>`
    Autoscaler { region: String, id: String },
}

impl SvidRole {
    /// Constructs a `Worker` role (`region/<region>/worker/<id>`).
    pub fn worker(region: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Worker {
            region: region.into(),
            id: id.into(),
        }
    }

    /// Constructs a `Switch` role (`region/<region>/switch/<id>`).
    pub fn switch(region: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Switch {
            region: region.into(),
            id: id.into(),
        }
    }

    /// Constructs an `Edge` role (`region/<region>/edge/<id>`).
    pub fn edge(region: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Edge {
            region: region.into(),
            id: id.into(),
        }
    }

    /// Constructs an `Api` role (`region/<region>/api/<id>`).
    pub fn api(region: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Api {
            region: region.into(),
            id: id.into(),
        }
    }

    /// Constructs a `Scheduler` role (`region/<region>/scheduler/<id>`).
    pub fn scheduler(region: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Scheduler {
            region: region.into(),
            id: id.into(),
        }
    }

    /// Constructs a `Log` role (`region/<region>/log/<shard>/<node>`).
    pub fn log(
        region: impl Into<String>,
        shard: impl Into<String>,
        node: impl Into<String>,
    ) -> Self {
        Self::Log {
            region: region.into(),
            shard: shard.into(),
            node: node.into(),
        }
    }

    /// Constructs a `Membership` role (`region/<region>/membership/<node>`).
    pub fn membership(region: impl Into<String>, node: impl Into<String>) -> Self {
        Self::Membership {
            region: region.into(),
            node: node.into(),
        }
    }

    /// Constructs an `Autoscaler` role (`region/<region>/autoscaler/<id>`).
    pub fn autoscaler(region: impl Into<String>, id: impl Into<String>) -> Self {
        Self::Autoscaler {
            region: region.into(),
            id: id.into(),
        }
    }

    /// Returns the coarse [`SvidRoleKind`] for this role.
    pub const fn kind(&self) -> SvidRoleKind {
        match self {
            Self::Worker { .. } => SvidRoleKind::Worker,
            Self::Switch { .. } => SvidRoleKind::Switch,
            Self::Edge { .. } => SvidRoleKind::Edge,
            Self::Api { .. } => SvidRoleKind::Api,
            Self::Scheduler { .. } => SvidRoleKind::Scheduler,
            Self::Log { .. } => SvidRoleKind::Log,
            Self::Membership { .. } => SvidRoleKind::Membership,
            Self::Autoscaler { .. } => SvidRoleKind::Autoscaler,
        }
    }

    /// Returns the region component of this role.
    pub fn region(&self) -> &str {
        match self {
            Self::Worker { region, .. }
            | Self::Switch { region, .. }
            | Self::Edge { region, .. }
            | Self::Api { region, .. }
            | Self::Scheduler { region, .. }
            | Self::Log { region, .. }
            | Self::Membership { region, .. }
            | Self::Autoscaler { region, .. } => region,
        }
    }

    /// Formats the role into its canonical SPIFFE path (without a leading `/`).
    pub fn to_path(&self) -> String {
        match self {
            Self::Worker { region, id } => format!("region/{region}/worker/{id}"),
            Self::Switch { region, id } => format!("region/{region}/switch/{id}"),
            Self::Edge { region, id } => format!("region/{region}/edge/{id}"),
            Self::Api { region, id } => format!("region/{region}/api/{id}"),
            Self::Scheduler { region, id } => format!("region/{region}/scheduler/{id}"),
            Self::Log {
                region,
                shard,
                node,
            } => format!("region/{region}/log/{shard}/{node}"),
            Self::Membership { region, node } => format!("region/{region}/membership/{node}"),
            Self::Autoscaler { region, id } => format!("region/{region}/autoscaler/{id}"),
        }
    }

    /// Validates that all path segments in this role are legal SPIFFE path segments.
    pub fn validate(&self) -> Result<(), SvidError> {
        match self {
            Self::Worker { region, id }
            | Self::Switch { region, id }
            | Self::Edge { region, id }
            | Self::Api { region, id }
            | Self::Scheduler { region, id }
            | Self::Autoscaler { region, id } => {
                validate_segment(region)?;
                validate_segment(id)?;
            }
            Self::Log {
                region,
                shard,
                node,
            } => {
                validate_segment(region)?;
                validate_segment(shard)?;
                validate_segment(node)?;
            }
            Self::Membership { region, node } => {
                validate_segment(region)?;
                validate_segment(node)?;
            }
        }
        Ok(())
    }

    /// Parses a canonical SPIFFE workload path (with or without a leading `/`) into an [`SvidRole`].
    pub fn parse_path(path: &str) -> Result<Self, SvidError> {
        let trimmed = path.strip_prefix('/').unwrap_or(path);
        validate_path(trimmed)?;
        let parts: Vec<&str> = trimmed.split('/').collect();
        match parts.as_slice() {
            ["region", region, "worker", id] => Ok(Self::worker(*region, *id)),
            ["region", region, "switch", id] => Ok(Self::switch(*region, *id)),
            ["region", region, "edge", id] => Ok(Self::edge(*region, *id)),
            ["region", region, "api", id] => Ok(Self::api(*region, *id)),
            ["region", region, "scheduler", id] => Ok(Self::scheduler(*region, *id)),
            ["region", region, "log", shard, node] => Ok(Self::log(*region, *shard, *node)),
            ["region", region, "membership", node] => Ok(Self::membership(*region, *node)),
            ["region", region, "autoscaler", id] => Ok(Self::autoscaler(*region, *id)),
            _ => Err(SvidError::InvalidRolePath(format!(
                "unrecognized canonical role path: {trimmed}"
            ))),
        }
    }
}

/// Authorization policy matching authenticated peer [`SvidId`]s on an mTLS link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPolicy {
    /// Allow any valid peer inside the given trust domain.
    AnyInTrustDomain(String),
    /// Allow peers in the given trust domain whose canonical [`SvidRoleKind`] is in the allowlist.
    RolesInTrustDomain {
        trust_domain: String,
        allowed_roles: HashSet<SvidRoleKind>,
    },
    /// Allow peers in the given trust domain and region whose canonical [`SvidRoleKind`] is in the allowlist.
    RolesInRegion {
        trust_domain: String,
        region: String,
        allowed_roles: HashSet<SvidRoleKind>,
    },
    /// Allow only peers matching one of the exact [`SvidId`]s.
    Exact(HashSet<SvidId>),
}

/// Alias for [`PeerPolicy`] for ergonomic per-link configuration.
pub type AllowedPeers = PeerPolicy;

impl PeerPolicy {
    /// Allows any peer authenticated under `trust_domain`.
    pub fn any_in_trust_domain(trust_domain: impl Into<String>) -> Self {
        Self::AnyInTrustDomain(trust_domain.into())
    }

    /// Allows peers in `trust_domain` with any of the specified [`SvidRoleKind`]s.
    pub fn roles_in_trust_domain(
        trust_domain: impl Into<String>,
        roles: impl IntoIterator<Item = SvidRoleKind>,
    ) -> Self {
        Self::RolesInTrustDomain {
            trust_domain: trust_domain.into(),
            allowed_roles: roles.into_iter().collect(),
        }
    }

    /// Allows peers in `trust_domain` and `region` with any of the specified [`SvidRoleKind`]s.
    pub fn roles_in_region(
        trust_domain: impl Into<String>,
        region: impl Into<String>,
        roles: impl IntoIterator<Item = SvidRoleKind>,
    ) -> Self {
        Self::RolesInRegion {
            trust_domain: trust_domain.into(),
            region: region.into(),
            allowed_roles: roles.into_iter().collect(),
        }
    }

    /// Allows only a single exact [`SvidId`].
    pub fn exact(id: SvidId) -> Self {
        let mut set = HashSet::with_capacity(1);
        set.insert(id);
        Self::Exact(set)
    }

    /// Allows any of the exact [`SvidId`]s in `ids`.
    pub fn exact_set(ids: impl IntoIterator<Item = SvidId>) -> Self {
        Self::Exact(ids.into_iter().collect())
    }

    /// Evaluates whether `peer` is authorized by this policy.
    pub fn verify(&self, peer: &SvidId) -> Result<(), SvidError> {
        match self {
            Self::AnyInTrustDomain(td) => {
                if &peer.trust_domain == td {
                    Ok(())
                } else {
                    Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: format!("expected trust domain {td}, got {}", peer.trust_domain),
                    })
                }
            }
            Self::RolesInTrustDomain {
                trust_domain,
                allowed_roles,
            } => {
                if &peer.trust_domain != trust_domain {
                    return Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: format!(
                            "expected trust domain {trust_domain}, got {}",
                            peer.trust_domain
                        ),
                    });
                }
                let role = peer.role().map_err(|e| SvidError::UnauthorizedPeer {
                    peer: peer.to_spiffe_uri(),
                    reason: e.to_string(),
                })?;
                if allowed_roles.contains(&role.kind()) {
                    Ok(())
                } else {
                    Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: format!("role {:?} is not allowed", role.kind()),
                    })
                }
            }
            Self::RolesInRegion {
                trust_domain,
                region,
                allowed_roles,
            } => {
                if &peer.trust_domain != trust_domain {
                    return Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: format!(
                            "expected trust domain {trust_domain}, got {}",
                            peer.trust_domain
                        ),
                    });
                }
                let role = peer.role().map_err(|e| SvidError::UnauthorizedPeer {
                    peer: peer.to_spiffe_uri(),
                    reason: e.to_string(),
                })?;
                if role.region() != region {
                    return Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: format!("expected region {region}, got {}", role.region()),
                    });
                }
                if allowed_roles.contains(&role.kind()) {
                    Ok(())
                } else {
                    Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: format!("role {:?} is not allowed", role.kind()),
                    })
                }
            }
            Self::Exact(allowed) => {
                let normalized = SvidId::new(&peer.trust_domain, peer.normalized_path());
                if allowed.contains(peer) || allowed.contains(&normalized) {
                    Ok(())
                } else {
                    Err(SvidError::UnauthorizedPeer {
                        peer: peer.to_spiffe_uri(),
                        reason: "peer identity is not in exact allowlist".into(),
                    })
                }
            }
        }
    }

    /// Returns `true` if `peer` is authorized by this policy.
    pub fn allows(&self, peer: &SvidId) -> bool {
        self.verify(peer).is_ok()
    }
}

pub(crate) fn validate_trust_domain(td: &str) -> Result<(), SvidError> {
    if td.is_empty() || td.len() > 255 {
        return Err(SvidError::InvalidSpiffeUri(
            "trust domain must be 1..=255 bytes".into(),
        ));
    }
    if !td
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'_'))
    {
        return Err(SvidError::InvalidSpiffeUri(format!(
            "trust domain contains invalid characters: {td}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_path(path: &str) -> Result<(), SvidError> {
    if path.is_empty() {
        return Err(SvidError::InvalidSpiffeUri("path must not be empty".into()));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(SvidError::InvalidSpiffeUri(
            "path must not have leading or trailing slash".into(),
        ));
    }
    for seg in path.split('/') {
        validate_segment(seg)?;
    }
    Ok(())
}

pub(crate) fn validate_segment(seg: &str) -> Result<(), SvidError> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(SvidError::InvalidSpiffeUri(format!(
            "invalid path segment: {seg:?}"
        )));
    }
    if !seg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return Err(SvidError::InvalidSpiffeUri(format!(
            "path segment contains invalid characters: {seg:?}"
        )));
    }
    Ok(())
}
