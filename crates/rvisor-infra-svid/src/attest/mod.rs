//! Per-hyperscaler [`NodeAttestor`] implementations driving the worker
//! `Provisioning -> Attesting -> Joining` bootstrap path.

mod aws;
mod bare_metal;
mod registry;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use crate::ca::now_unix_secs;
use crate::identity::SvidId;

pub use aws::{AwsIidAttestor, AwsIidConfig, AwsIidEvidence, AwsIidTrustKey};
pub use bare_metal::{BareMetalEvidence, BareMetalKeyAttestor, StaticTokenAttestor};
pub use registry::AttestorRegistry;

/// Generic per-hyperscaler node attestation interface used during worker bootstrap
/// (`Provisioning -> Attesting -> Joining`).
pub trait NodeAttestor: Send + Sync {
    /// Hyperscaler or environment identifier (for example, `"aws"`, `"bare-metal"`, `"static-token"`).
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

pub(super) type ClockFn = Arc<dyn Fn() -> i64 + Send + Sync>;

pub(super) fn system_clock() -> ClockFn {
    Arc::new(now_unix_secs)
}
