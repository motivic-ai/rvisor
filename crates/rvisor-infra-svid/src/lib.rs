#![forbid(unsafe_code)]

//! Per-connection mTLS 1.3 X.509-SVID issuance, verification, per-hyperscaler node attestation,
//! and zero-downtime key rotation (`rvisor-infra-svid`).
//!
//! Covers all internal control-plane, worker, and cross-region links (`RVSC`, `RVSP`, `RVMB`,
//! `RVDT`, Raft, worker-to-control). Owned by the `control` swath.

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

    /// Formats the identity as a `spiffe://<trust_domain>/<path>` URI.
    pub fn to_spiffe_uri(&self) -> String {
        let trimmed = self.path.trim_start_matches('/');
        format!("spiffe://{}/{}", self.trust_domain, trimmed)
    }
}

/// Generic per-hyperscaler node attestation interface used during worker bootstrap
/// (`Provisioning -> Attesting -> Joining`).
pub trait NodeAttestor: Send + Sync {
    /// Hyperscaler or environment identifier (for example, `"aws"`, `"gcp"`, `"bare-metal"`).
    fn provider(&self) -> &str;

    /// Verifies a node's attestation evidence and returns the attested `SvidId` on success.
    fn attest(&self, evidence: &[u8]) -> Result<SvidId, AttestationError>;
}

/// Errors produced during node attestation or SVID issuance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttestationError {
    /// The attestation evidence could not be parsed or failed cryptographic verification.
    InvalidEvidence(String),
    /// The underlying provider or attestor is not yet configured.
    Unconfigured,
}

impl core::fmt::Display for AttestationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidEvidence(msg) => write!(f, "invalid attestation evidence: {msg}"),
            Self::Unconfigured => write!(f, "node attestor is not configured"),
        }
    }
}

impl std::error::Error for AttestationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_spiffe_uri() {
        let id = SvidId::new("rvisor.internal", "/region/us-west/worker/w1");
        assert_eq!(
            id.to_spiffe_uri(),
            "spiffe://rvisor.internal/region/us-west/worker/w1"
        );
    }
}
